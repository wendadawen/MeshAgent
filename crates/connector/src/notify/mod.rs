//! 跨平台系统通知核心引擎（桌面端与移动端共享）。
//!
//! 统一封装：
//! - 通知点击定位目标与白名单 ID 校验（[`NotifyTarget`]、[`NotifyTargetKind`]）；
//! - 启动/重载期与运行态互斥的单槽点击状态机（[`NotificationRelay`]）；
//! - 按 Hub 隔离的实时事件通知决策、协作/排队降噪、补齐窗口汇总与有界去重（[`NotifyEngine`]）。

mod consumer;
mod dismiss;
mod reconcile;
mod ring;
mod session_cache;
mod state;
pub(crate) mod target;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use mesh_protocol::{ApprovalRequest, EventEnvelope, QuestionRequest, Reply};
use serde::Deserialize;

use self::dismiss::process_envelope_in_state;
use self::ring::SentTargetRing;
use self::state::{ConnectedTransition, HubNotifyState, RequestKey};

pub use self::consumer::run_notify_consumer;
#[cfg(test)]
use self::consumer::{ConnectionAction, apply_connection_state, reconcile_connection_states};
pub use self::target::{
    FIRST_NOTIFICATION_ID, MAX_VISIBLE_NOTIFICATIONS, NotificationRelay, NotifyTarget,
    NotifyTargetKind, TAP_ACTION_ID,
};

/// 与前端 `NotifySyncPrefs` 对齐的通知偏好开关。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyPrefs {
    pub done: bool,
    pub failed: bool,
    pub approval: bool,
    pub sound: bool,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self {
            done: true,
            failed: true,
            approval: true,
            sound: false,
        }
    }
}

/// 待投递给平台系统通知插件的渲染载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPayload {
    pub title: String,
    pub body: String,
    pub target: Option<NotifyTarget>,
    /// 用户关闭声音或已有卡片刷新时走静默渠道。
    pub silent: bool,
}

/// 内部伴随 `hub_summary` 请求键集合的通知产出，彻底解耦易串味的共享 `last_summary_keys`。
struct BuiltNotice {
    payload: NotificationPayload,
    summary_keys: Option<HashMap<RequestKey, bool>>,
}

/// 在单次 `deliver` 回调期间临时绑定汇总请求键并在退出/取消时自动清空的 RAII 守卫。
struct SummaryScope<'a> {
    engine: &'a NotifyEngine,
}

impl Drop for SummaryScope<'_> {
    fn drop(&mut self) {
        *lock_unpoisoned(&self.engine.inflight_summary) = None;
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type InflightSummary = Option<(String, NotifyTargetKind, HashMap<RequestKey, bool>)>;

/// 多 Hub 原生通知引擎：按 Hub 隔离会话归属、标题、补齐窗口、点击定位映射与事件去重，可选持久化已展示的点击定位。
/// 锁序严格固定为 `hubs` → `sent_targets`（`inflight_summary` 独立短锁不嵌套），确保零死锁。
#[derive(Default)]
pub struct NotifyEngine {
    prefs: Mutex<NotifyPrefs>,
    hubs: Mutex<BTreeMap<String, HubNotifyState>>,
    sent_targets: Mutex<SentTargetRing>,
    inflight_summary: Mutex<InflightSummary>,
    relay: NotificationRelay,
}

impl NotifyEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从应用私有目录取回上次进程实际展示过的点击目标。
    pub fn in_app_dir(dir: &std::path::Path) -> Self {
        Self {
            sent_targets: Mutex::new(SentTargetRing::open(dir)),
            ..Self::default()
        }
    }

    pub fn confirm_display(&self, id: i32) {
        lock_unpoisoned(&self.sent_targets).confirm_display(id);
    }

    /// 同步前端通知开关。
    pub fn set_prefs(&self, prefs: NotifyPrefs) {
        *lock_unpoisoned(&self.prefs) = prefs;
    }

    /// 连接就绪时同步游标，返回稳态、正向跳号或清库重置迁移结果。
    #[cfg(test)]
    fn on_connected(&self, hub_id: &str, latest_seq: u64) -> ConnectedTransition {
        lock_unpoisoned(&self.hubs)
            .entry(hub_id.to_owned())
            .or_default()
            .on_connected(latest_seq)
    }

    /// 结合在线态与物理连接代同步游标（无感热切链不重置 `catchup_until`）。
    fn on_connected_state(
        &self,
        hub_id: &str,
        latest_seq: u64,
        conn_gen: u64,
        was_online: bool,
    ) -> ConnectedTransition {
        lock_unpoisoned(&self.hubs)
            .entry(hub_id.to_owned())
            .or_default()
            .on_connected_state(latest_seq, conn_gen, was_online)
    }

    fn on_disconnected(&self, hub_id: &str) {
        if let Some(state) = lock_unpoisoned(&self.hubs).get_mut(hub_id) {
            state.on_disconnected();
        }
    }

    /// 广播 `Lagged` 时仅清空实际溢出 Hub 的易脏排队与子会话运行态缓存，绝不影响健康 Hub。
    fn reset_volatile_sessions(&self, hub_ids: &HashSet<String>) {
        let mut hubs = lock_unpoisoned(&self.hubs);
        for hub_id in hub_ids {
            if let Some(state) = hubs.get_mut(hub_id) {
                state.sessions.reset_volatile_state();
            }
        }
    }

    /// 广播 `Lagged` 后对账在线 Hub 游标：新上线、清库重建（序号倒退）或切链跳号时同步补齐窗口。
    fn reconcile_connected(
        &self,
        hub_id: &str,
        latest_seq: u64,
        conn_gen: u64,
        was_connected: bool,
    ) -> ConnectedTransition {
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let transition = if !was_connected
            || state.last_seen_seq != latest_seq
            || state.reconciled_seq > latest_seq
        {
            state.on_connected(latest_seq)
        } else {
            ConnectedTransition::Steady
        };
        state.connection = Some(conn_gen);
        transition
    }

    fn needs_pending_check(&self, hub_id: &str) -> bool {
        lock_unpoisoned(&self.hubs)
            .get(hub_id)
            .is_some_and(HubNotifyState::has_any_active_deferred_questions)
            || lock_unpoisoned(&self.sent_targets).has_visible_decisions(hub_id)
    }

    fn has_active_catchup(&self, hub_id: &str) -> bool {
        lock_unpoisoned(&self.hubs)
            .get(hub_id)
            .is_some_and(|state| state.catchup_until.is_some())
    }

    /// 补齐窗口静默超时收敛：解除 `catchup_until` 抑制并释放滞留的未决审批/提问汇总。
    fn finish_catchup_timeout(&self, hub_id: &str) -> Vec<BuiltNotice> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let Some(state) = hubs.get_mut(hub_id).filter(|s| s.catchup_until.is_some()) else {
            return Vec::new();
        };
        state.finish_catchup(hub_id, prefs)
    }

    /// 返回发起 `ListPending` 对账前该 Hub 已知的权威水位。
    fn reconcile_watermark(&self, hub_id: &str) -> u64 {
        lock_unpoisoned(&self.hubs)
            .get(hub_id)
            .map_or(0, HubNotifyState::reconcile_watermark)
    }

    /// 移除 Hub 时彻底清理该 Hub 的缓存状态、已发通知目标映射与待认领目标，并返回待从通知栏撤回的旧 ID。
    pub fn clear_hub(&self, hub_id: &str) -> Vec<i32> {
        let ids = {
            let mut hubs = lock_unpoisoned(&self.hubs);
            hubs.remove(hub_id);
            lock_unpoisoned(&self.sent_targets).remove_hub(hub_id)
        };
        self.clear_inflight_summary(hub_id);
        self.relay.clear_hub(hub_id);
        ids
    }

    /// Hub 清库重置时撤回旧库在通知栏与待认领槽中的历史卡片，同时保留刚建立的新 `catchup_until`。
    fn clear_hub_notifications(&self, hub_id: &str) -> Vec<i32> {
        let ids = lock_unpoisoned(&self.sent_targets).remove_hub(hub_id);
        self.clear_inflight_summary(hub_id);
        self.relay.clear_hub(hub_id);
        ids
    }

    fn clear_inflight_summary(&self, hub_id: &str) {
        let mut slot = lock_unpoisoned(&self.inflight_summary);
        if slot.as_ref().is_some_and(|(h, _, _)| h == hub_id) {
            *slot = None;
        }
    }

    /// WebView 开始加载、重载或销毁时复位就绪位，确保就绪前到达的通知点击进入单条暂存槽。
    pub fn mark_not_ready(&self) {
        self.relay.mark_not_ready();
    }

    /// 前端就绪后认领并清空暂存目标；若暂存期间对应请求已解决，自动退化去掉 `requestId`。
    pub fn take_pending(&self) -> Option<NotifyTarget> {
        Some(self.degrade_resolved_request(self.relay.take_pending()?))
    }

    /// 消费平台通知点击动作：仅放行 `tap`，绝不自动批准或执行命令。
    ///
    /// 安全边界：仅信任 `sent_targets` 登记且未消费的真实通知 ID，绝不采信外部 Intent
    /// 自带 `extra` 覆写目标、跨 Hub 引导或重放已消费 ID。
    /// 单一消费：前端未就绪时仅写入 `pending` 并返回 `None`；前端已就绪时仅返回 `Some(target)` 供实时转发。
    pub fn resolve_click<F>(
        &self,
        action_id: &str,
        notif_id: Option<i32>,
        has_hub: F,
    ) -> Option<NotifyTarget>
    where
        F: Fn(&str) -> bool,
    {
        if action_id != TAP_ACTION_ID {
            return None;
        }
        let raw_target = notif_id.and_then(|id| lock_unpoisoned(&self.sent_targets).take(id))?;
        if !has_hub(&raw_target.hub_id) {
            return None;
        }
        let target = self.degrade_resolved_request(raw_target);
        self.relay.route(target, true)
    }

    /// 实时 `emit` 失败时的回存兜底：写入单槽 `pending` 供重载认领，且不复位 `ready`，避免后续点击卡死。
    pub fn stash_failed_emit(&self, target: NotifyTarget) {
        self.relay.stash_failed_emit(target);
    }

    /// 为当次 `hub_summary` 投递绑定关联请求键，并返回与现有汇总槽合并后的真实数量与类型。
    /// 过滤已解决/归档项后为空则返回 `None` 跳过展示。
    fn scope_summary_keys(
        &self,
        hub_id: &str,
        kind: NotifyTargetKind,
        mut summary_keys: HashMap<RequestKey, bool>,
    ) -> Option<(SummaryScope<'_>, usize, NotifyTargetKind)> {
        let hubs = lock_unpoisoned(&self.hubs);
        let state_ref = hubs.get(hub_id);
        if let Some(state) = state_ref {
            summary_keys.retain(|(sid, id), _| {
                !state.sessions.archived(sid.as_deref())
                    && !state.is_request_resolved(sid.as_deref(), id)
            });
        }
        if summary_keys.is_empty() {
            return None;
        }
        let (total, merged_kind) = lock_unpoisoned(&self.sent_targets).preview_summary_merge(
            hub_id,
            &summary_keys,
            |(sid, id)| {
                state_ref.is_none_or(|state| {
                    !state.sessions.archived(sid.as_deref())
                        && !state.is_request_resolved(sid.as_deref(), id)
                })
            },
        );
        let effective_kind = if total == 0 { kind } else { merged_kind };
        drop(hubs);
        *lock_unpoisoned(&self.inflight_summary) =
            Some((hub_id.to_owned(), effective_kind, summary_keys));
        Some((SummaryScope { engine: self }, total, effective_kind))
    }

    /// 显式携带关联请求键登记 `hub_summary` 汇总槽：过滤已解决/归档项后为空则返回 `None` 不登记可见槽。
    fn register_summary_target(
        &self,
        target: NotifyTarget,
        mut summary_keys: HashMap<RequestKey, bool>,
    ) -> Option<(i32, Vec<i32>)> {
        let hubs = lock_unpoisoned(&self.hubs);
        let state_ref = hubs.get(&target.hub_id);
        if let Some(state) = state_ref {
            summary_keys.retain(|(sid, id), _| {
                !state.sessions.archived(sid.as_deref())
                    && !state.is_request_resolved(sid.as_deref(), id)
            });
        }
        if summary_keys.is_empty() {
            return None;
        }
        let verified_seq = state_ref
            .map(|state| state.max_verified_seq(summary_keys.keys()))
            .unwrap_or(0);
        let mut ring = lock_unpoisoned(&self.sent_targets);
        let res = ring.register(target, Some(summary_keys), |(sid, id)| {
            state_ref.is_none_or(|state| {
                !state.sessions.archived(sid.as_deref())
                    && !state.is_request_resolved(sid.as_deref(), id)
            })
        });
        if let Some((id, _)) = &res {
            ring.set_verified_seq(*id, verified_seq);
        }
        res
    }

    /// 发送带定位目标的系统通知前登记或复用同会话槽位，返回 `Some((通知 ID, 超限需撤回的旧 ID))`；
    /// 若 `hub_summary` 关联请求在并发归档/解决后已为空，返回 `None` 跳过弹窗以防产生僵尸通知。
    pub fn register_sent_target(&self, target: NotifyTarget) -> Option<(i32, Vec<i32>)> {
        let scoped = if target.session_id.is_none()
            && target.request_id.is_none()
            && matches!(
                target.kind,
                NotifyTargetKind::Approval | NotifyTargetKind::Question
            ) {
            let mut slot = lock_unpoisoned(&self.inflight_summary);
            if slot.as_ref().is_some_and(|(h, k, _)| {
                h == &target.hub_id
                    && (*k == target.kind
                        || (*k == NotifyTargetKind::Approval
                            && target.kind == NotifyTargetKind::Question))
            }) {
                slot.take().map(|(_, _, keys)| keys)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(keys) = scoped {
            // 汇总目标在并发归档/解决后若无有效请求键，绝不能降级落入非汇总槽或返回 id=0 僵尸通知。
            return self.register_summary_target(target, keys);
        }
        // 非汇总目标（含空 session_id 单条决策）在 hubs -> sent_targets 原子锁序下复检归档与已解决状态，防幽灵弹窗。
        let hubs = lock_unpoisoned(&self.hubs);
        let verified_seq = if let Some(state) = hubs.get(&target.hub_id) {
            if state.sessions.archived(target.session_id.as_deref()) {
                return None;
            }
            if let Some(rid) = target.request_id.as_deref() {
                if state.is_request_resolved(target.session_id.as_deref(), rid) {
                    return None;
                }
                state.verified_seq_for(target.session_id.as_deref(), rid)
            } else {
                0
            }
        } else {
            0
        };
        let mut ring = lock_unpoisoned(&self.sent_targets);
        let res = ring.register(target, None, |_| true)?;
        if verified_seq > 0 {
            ring.set_verified_seq(res.0, verified_seq);
        }
        Some(res)
    }

    /// 平台发送失败时回收已预登记的通知 ID，避免占用映射表槽位。
    pub fn unregister_sent_target(&self, id: i32) {
        lock_unpoisoned(&self.sent_targets).remove(id);
    }

    /// 撤回指定会话当前在通知栏展示的通知，并返回 `(需取消的通知 ID, 需原地刷新的 (汇总通知 ID, 载荷))`。
    pub fn dismiss_session(
        &self,
        hub_id: &str,
        session_id: &str,
    ) -> (Vec<i32>, Vec<(i32, NotificationPayload)>) {
        lock_unpoisoned(&self.sent_targets).dismiss_session(hub_id, session_id)
    }

    /// 撤回全部历史完成/失败提醒（保留其他会话尚未处理的审批与提问），返回需取消的 ID 列表。
    pub fn dismiss_informational(&self) -> Vec<i32> {
        lock_unpoisoned(&self.sent_targets).dismiss_informational()
    }

    /// 从常规 RPC 返回中被动缓存会话标题与真实归属（`parent_id`），用于协作降噪与友好标题展示。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        lock_unpoisoned(&self.hubs)
            .entry(hub_id.to_owned())
            .or_default()
            .observe_reply(reply);
    }

    fn process_envelope_notices_inner(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> (Vec<BuiltNotice>, Vec<i32>, bool) {
        if envelope.seq == 0 {
            return (Vec::new(), Vec::new(), false);
        }
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let mut ring = lock_unpoisoned(&self.sent_targets);
        process_envelope_in_state(state, &mut ring, prefs, hub_id, envelope)
    }

    /// 消费单条实时事件：在 `seq > last_seen_seq` 锁域内同步计算过期通知撤回 ID 与待展示载荷，
    /// 彻底阻止历史/重复帧误撤新通知或重复弹窗；仅跳过已由 `ListPending` 证实存活的高水位决策卡。
    #[cfg(test)]
    fn process_envelope_notices(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> (Vec<BuiltNotice>, Vec<i32>) {
        let (out, ids, _) = self.process_envelope_notices_inner(hub_id, envelope);
        (out, ids)
    }

    #[cfg(test)]
    fn process_envelope(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> (Vec<NotificationPayload>, Vec<i32>) {
        let (notices, ids) = self.process_envelope_notices(hub_id, envelope);
        (notices.into_iter().map(|n| n.payload).collect(), ids)
    }

    /// 仅结算满足存活条件且未进入 `ListPending` 在线对账的 Hub 补齐摘要；
    /// 已移除 Hub 直接清空暂存，在线待对账 Hub 保留暂存仅在 `ListPending` 失败/超时时回退结算。
    fn drain_catchups_for(
        &self,
        mut is_alive: impl FnMut(&str) -> bool,
        mut skip_reconciling: impl FnMut(&str) -> bool,
    ) -> Vec<(String, BuiltNotice)> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let mut out = Vec::new();
        for (hub_id, state) in hubs.iter_mut() {
            if !is_alive(hub_id) {
                state.clear_catchup_pending();
                continue;
            }
            if skip_reconciling(hub_id) {
                continue;
            }
            if let Some(summary) = state.drain_summary(hub_id, prefs) {
                out.push((hub_id.clone(), summary));
            }
        }
        out
    }

    /// `ListPending` 对账失败或超时时，回退结算该 Hub 保留的补齐摘要。
    fn drain_catchup_for_hub(&self, hub_id: &str) -> Option<BuiltNotice> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        hubs.get_mut(hub_id)
            .and_then(|state| state.drain_summary_with_resync_backup(hub_id, prefs))
    }

    /// 广播溢出仅结算已有摘要，缓冲区里仍可能有截止序号之前的历史帧。
    #[cfg(test)]
    fn drain_catchups(&self) -> Vec<NotificationPayload> {
        self.drain_catchups_for(|_| true, |_| false)
            .into_iter()
            .map(|(_, notice)| notice.payload)
            .collect()
    }

    /// 服务端显式要求重同步时对齐游标（清库倒退时复位状态并返回 `true`）并彻底清空旧补齐暂存。
    fn on_stream_resync(&self, hub_id: &str, latest_seq: u64) -> bool {
        lock_unpoisoned(&self.hubs)
            .entry(hub_id.to_owned())
            .or_default()
            .on_stream_resync(latest_seq)
    }

    /// 重同步拉取 `ListPending` 快照后在 `hubs -> sent_targets` 原子锁域内对账未决审批与提问：
    /// 同步标记快照中已消失的旧审批/提问已解决并返回需撤回的通知 ID；保护快照后新到的实时请求。
    fn reconcile_pending_notice(
        &self,
        hub_id: &str,
        snapshot_seq: Option<u64>,
        active_turns: Option<&HashMap<String, String>>,
        approvals: &[ApprovalRequest],
        questions: &[QuestionRequest],
    ) -> (Option<BuiltNotice>, Vec<i32>) {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let (notice, live_keys, cutoff) = state.reconcile_pending(
            hub_id,
            prefs,
            snapshot_seq,
            active_turns,
            approvals,
            questions,
        );
        let (dismiss_ids, vanished, refreshed) =
            lock_unpoisoned(&self.sent_targets).dismiss_stale_decisions(hub_id, &live_keys, cutoff);
        for (sid, req_id) in vanished {
            state.mark_request_resolved(sid.as_deref(), &req_id);
        }
        let notice = notice.or_else(|| refreshed.into_iter().next());
        (notice, dismiss_ids)
    }

    #[cfg(test)]
    fn reconcile_pending(
        &self,
        hub_id: &str,
        snapshot_seq: Option<u64>,
        approvals: &[ApprovalRequest],
        questions: &[QuestionRequest],
    ) -> (Option<NotificationPayload>, Vec<i32>) {
        let (notice, ids) =
            self.reconcile_pending_notice(hub_id, snapshot_seq, None, approvals, questions);
        (notice.map(|n| n.payload), ids)
    }

    fn degrade_resolved_request(&self, mut target: NotifyTarget) -> NotifyTarget {
        if !matches!(
            target.kind,
            NotifyTargetKind::Approval | NotifyTargetKind::Question
        ) {
            return target;
        }
        let Some(request_id) = target.request_id.as_deref() else {
            return target;
        };
        let resolved = lock_unpoisoned(&self.hubs)
            .get(&target.hub_id)
            .is_some_and(|state| {
                state.is_request_resolved(target.session_id.as_deref(), request_id)
            });
        if resolved {
            target.request_id = None;
        }
        target
    }
}

#[cfg(test)]
mod click_tests;
#[cfg(test)]
mod connection_tests;
#[cfg(test)]
mod fix2_tests;
#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod reconcile_edge_tests;
#[cfg(test)]
mod reconcile_tests;
#[cfg(test)]
mod tests;
