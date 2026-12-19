//! 跨平台系统通知核心引擎（桌面端与移动端共享）。
//!
//! 统一封装：
//! - 通知点击定位目标与白名单 ID 校验（[`NotifyTarget`]、[`NotifyTargetKind`]）；
//! - 启动/重载期与运行态互斥的单槽点击状态机（[`NotificationRelay`]）；
//! - 按 Hub 隔离的实时事件通知决策、协作/排队降噪、补齐窗口汇总与有界去重（[`NotifyEngine`]）。

mod session_cache;
mod state;
mod target;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use mesh_protocol::{ApprovalRequest, Command, Event, EventEnvelope, QuestionRequest, Reply};
use serde::Deserialize;
use tokio::task::JoinSet;

use crate::pool::HubPool;
use crate::traits::{ConnectionState, HubEvent};

use self::state::HubNotifyState;
use self::target::SentTargetRing;

pub use self::target::{
    EXTRA_TARGET_KEY, NotificationRelay, NotifyTarget, NotifyTargetKind, TAP_ACTION_ID,
};

/// 与前端 `NotifySyncPrefs` 对齐的通知偏好开关。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyPrefs {
    pub done: bool,
    pub failed: bool,
    pub approval: bool,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self {
            done: true,
            failed: true,
            approval: true,
        }
    }
}

/// 待投递给平台系统通知插件的渲染载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPayload {
    pub title: String,
    pub body: String,
    pub target: Option<NotifyTarget>,
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 多 Hub 原生通知引擎：按 Hub 隔离会话归属、标题、补齐窗口、点击定位映射与事件去重，纯内存、零额外 RPC。
#[derive(Default)]
pub struct NotifyEngine {
    prefs: Mutex<NotifyPrefs>,
    hubs: Mutex<BTreeMap<String, HubNotifyState>>,
    sent_targets: Mutex<SentTargetRing>,
    relay: NotificationRelay,
}

impl NotifyEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// 同步前端通知开关。
    pub fn set_prefs(&self, prefs: NotifyPrefs) {
        *lock_unpoisoned(&self.prefs) = prefs;
    }

    /// 连接就绪时同步游标：若检测到 Hub 建库重置（序号倒退）则复位该 Hub 全部状态，并标记补齐抑制窗口。
    pub fn on_connected(&self, hub_id: &str, latest_seq: u64) {
        lock_unpoisoned(&self.hubs)
            .entry(hub_id.to_owned())
            .or_default()
            .on_connected(latest_seq);
    }

    /// 广播 `Lagged` 后对账在线 Hub 游标：新上线、清库重建（序号倒退）或切链跳号时同步补齐窗口。
    pub fn reconcile_connected(&self, hub_id: &str, latest_seq: u64, was_connected: bool) {
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        if !was_connected || state.last_seen_seq != latest_seq {
            state.on_connected(latest_seq);
        }
    }

    /// 移除 Hub 时彻底清理该 Hub 的缓存状态、已发通知目标映射与待认领目标，防止跨 Hub 残留。
    pub fn clear_hub(&self, hub_id: &str) {
        lock_unpoisoned(&self.hubs).remove(hub_id);
        lock_unpoisoned(&self.sent_targets).remove_hub(hub_id);
        self.relay.clear_hub(hub_id);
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
    /// 安全边界：仅信任进程内 `sent_targets` 登记且未消费的真实通知 ID，绝不采信外部 Intent
    /// 自带 `extra` 覆写目标、跨 Hub 引导或重放已消费 ID；冷杀后映射为空则安全退化。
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

    /// 发送带定位目标的系统通知前登记有界映射，返回安全通知 ID。
    pub fn register_sent_target(&self, target: NotifyTarget) -> i32 {
        lock_unpoisoned(&self.sent_targets).register(target)
    }

    /// 平台发送失败时回收已预登记的通知 ID，避免占用映射表槽位。
    pub fn unregister_sent_target(&self, id: i32) {
        lock_unpoisoned(&self.sent_targets).remove(id);
    }

    /// 从常规 RPC 返回中被动缓存会话标题与真实归属（`parent_id`），用于协作降噪与友好标题展示。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    state.sessions.record_session(session, None);
                }
            }
            Reply::Session(session) => {
                state.sessions.record_session(session, None);
            }
            Reply::SessionDetail {
                session,
                queue,
                stats,
                events,
                collab,
                ..
            } => {
                // 队列和父会话可用详情游标；子会话有独立事件流，不能冒用父会话水位。
                let seq = stats
                    .as_ref()
                    .map(|s| s.as_of_seq)
                    .or_else(|| events.last().map(|e| e.seq));
                state.sessions.record_session(session, seq);
                state.sessions.record_queue(
                    Some(&session.id),
                    !session.archived && !queue.is_empty(),
                    seq,
                );
                for child in collab {
                    state.sessions.record_collab_child(&session.id, child);
                }
            }
            _ => {}
        }
    }

    /// 消费单条实时事件：按 Hub 隔离归属与去重，抑制协作/排队/补齐噪声，返回待展示的通知载荷列表。
    pub fn process_envelope(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> Vec<NotificationPayload> {
        // 画面不进入订阅通道；其余瞬态控制也不必取通知锁。
        if envelope.seq == 0 {
            return Vec::new();
        }
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let mut out = Vec::new();
        if envelope.seq <= state.last_seen_seq {
            return out;
        }

        let sid = effective_session_id(envelope.session_id.as_deref(), &envelope.event);

        if let Some(target_seq) = state.catchup_until {
            if envelope.seq <= target_seq {
                state.apply_state_event(envelope.seq, sid, &envelope.event);
                state.track_catchup_event(sid, &envelope.event);
                if envelope.seq == target_seq
                    && let Some(summary) = state.finish_catchup(hub_id, prefs)
                {
                    out.push(summary);
                }
                return out;
            }
            if let Some(summary) = state.finish_catchup(hub_id, prefs) {
                out.push(summary);
            }
        }

        state.apply_state_event(envelope.seq, sid, &envelope.event);
        if let Some(payload) = state.handle_live_event(hub_id, prefs, sid, &envelope.event) {
            out.push(payload);
        }
        out
    }

    /// 广播溢出仅结算已有摘要，缓冲区里仍可能有截止序号之前的历史帧。
    pub fn drain_catchups(&self) -> Vec<NotificationPayload> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let mut out = Vec::new();
        for (hub_id, state) in hubs.iter_mut() {
            if let Some(summary) = state.drain_summary(hub_id, prefs) {
                out.push(summary);
            }
        }
        out
    }

    /// 服务端显式要求重同步时对齐游标（清库倒退时复位状态）并彻底清空旧补齐暂存，避免对账失败产生幽灵通知。
    pub fn on_stream_resync(&self, hub_id: &str, latest_seq: u64) {
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        if state.last_seen_seq > latest_seq {
            *state = HubNotifyState::default();
        }
        state.last_seen_seq = latest_seq;
        state.catchup_until = None;
        state.clear_catchup_pending();
    }

    /// 重同步拉取 `ListPending` 快照后对账未决审批与提问：单条保留真实工具名与标题，多条合并为摘要。
    pub fn reconcile_pending(
        &self,
        hub_id: &str,
        approvals: &[ApprovalRequest],
        questions: &[QuestionRequest],
    ) -> Option<NotificationPayload> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        state.reconcile_pending(hub_id, prefs, approvals, questions)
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

/// 跟踪已连接集合并同步游标：
/// - 稳态心跳刷新携带的 `latest_seq` 与本地 `last_seen_seq` 相等，不重置现有补齐窗口；
/// - 建连、重连或无感切链带来序号回退（清库重建）或跳号（休眠补齐）时，均交由 `on_connected` 复位或开启补齐抑制窗口。
pub fn apply_connection_state(
    connected_hubs: &mut HashSet<String>,
    engine: &NotifyEngine,
    hub_id: &str,
    state: &ConnectionState,
) {
    match state {
        ConnectionState::Connected { latest_seq, .. } => {
            connected_hubs.insert(hub_id.to_owned());
            engine.on_connected(hub_id, *latest_seq);
        }
        ConnectionState::Connecting
        | ConnectionState::Disconnected { .. }
        | ConnectionState::Reconnecting { .. } => {
            connected_hubs.remove(hub_id);
        }
    }
}

/// 广播 `Lagged` 后用连接池最新快照对账 `connected_hubs` 与各 Hub 游标，防止漏掉清库重连致通知永久静音。
pub fn reconcile_connection_states(
    connected_hubs: &mut HashSet<String>,
    engine: &NotifyEngine,
    snapshots: &[(String, ConnectionState)],
) {
    let mut next_connected = HashSet::new();
    for (hub_id, state) in snapshots {
        if let ConnectionState::Connected { latest_seq, .. } = state {
            let was_connected = connected_hubs.contains(hub_id);
            next_connected.insert(hub_id.clone());
            engine.reconcile_connected(hub_id, *latest_seq, was_connected);
        }
    }
    *connected_hubs = next_connected;
}

type PendingReconcileResult = Option<(String, u64, Vec<ApprovalRequest>, Vec<QuestionRequest>)>;

fn bump_reconcile_gen(gens: &mut HashMap<String, u64>, hub_id: &str) -> u64 {
    let entry = gens.entry(hub_id.to_owned()).or_insert(0);
    *entry = entry.wrapping_add(1).max(1);
    *entry
}

fn spawn_pending_reconcile(
    tasks: &mut JoinSet<PendingReconcileResult>,
    gens: &mut HashMap<String, u64>,
    owner: &Weak<HubPool>,
    hub_id: String,
) {
    let epoch = bump_reconcile_gen(gens, &hub_id);
    let Some(pool) = owner.upgrade() else {
        return;
    };
    tasks.spawn(async move {
        let fetched = tokio::time::timeout(
            Duration::from_secs(5),
            pool.send_command(&hub_id, Command::ListPending),
        )
        .await;
        // 查询完毕立刻释放强引用，避免拖延连接池关闭。
        drop(pool);
        match fetched {
            Ok(Ok(Reply::Pending {
                approvals,
                questions,
            })) => Some((hub_id, epoch, approvals, questions)),
            Ok(Ok(_)) => None,
            Ok(Err(err)) => {
                tracing::debug!(hub = %hub_id, "重同步拉取待决对账失败: {err}");
                None
            }
            Err(_) => {
                tracing::debug!(hub = %hub_id, "重同步拉取待决对账超时");
                None
            }
        }
    });
}

/// 独立的原生通知消费者循环：订阅 `HubPool` 并经由 `NotifyEngine` 产出通知载荷交由平台层展示。
pub async fn run_notify_consumer<F, Fut>(
    pool: Arc<HubPool>,
    engine: Arc<NotifyEngine>,
    mut deliver: F,
) where
    F: FnMut(NotificationPayload, &'static str) -> Fut + Send,
    Fut: Future<Output = ()> + Send,
{
    let mut rx = pool.subscribe();
    let owner = Arc::downgrade(&pool);
    drop(pool);
    let mut connected_hubs: HashSet<String> = HashSet::new();
    let mut reconcile_gens: HashMap<String, u64> = HashMap::new();
    let mut reconcile_tasks: JoinSet<PendingReconcileResult> = JoinSet::new();
    loop {
        let event = tokio::select! {
            biased;
            Some(done) = reconcile_tasks.join_next(), if !reconcile_tasks.is_empty() => {
                if let Ok(Some((hub_id, epoch, approvals, questions))) = done
                    && reconcile_gens.get(&hub_id).copied() == Some(epoch)
                    && connected_hubs.contains(&hub_id)
                    && let Some(payload) = engine.reconcile_pending(&hub_id, &approvals, &questions)
                {
                    deliver(payload, "重同步待决对账通知发送失败").await;
                }
                continue;
            }
            ev = rx.recv() => match ev {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "原生通知事件流滞后，先重建订阅边界并按快照对账连接态，再异步对账待决请求"
                    );
                    let Some(pool) = owner.upgrade() else { break };
                    rx = pool.subscribe();
                    let snapshots = pool.snapshot_states();
                    drop(pool);
                    let prev_connected = connected_hubs.clone();
                    reconcile_connection_states(&mut connected_hubs, &engine, &snapshots);
                    for vanished in prev_connected.difference(&connected_hubs) {
                        bump_reconcile_gen(&mut reconcile_gens, vanished);
                    }
                    for payload in engine.drain_catchups() {
                        deliver(payload, "补齐汇总通知发送失败").await;
                    }
                    // 与 StreamLagged 共用同一异步 ListPending 对账路径，找回滞后缺口内丢失的待决审批/提问。
                    for hub_id in connected_hubs.iter().cloned() {
                        spawn_pending_reconcile(
                            &mut reconcile_tasks,
                            &mut reconcile_gens,
                            &owner,
                            hub_id,
                        );
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
        };
        match event {
            HubEvent::StateChanged { hub_id, state } => {
                if !matches!(state, ConnectionState::Connected { .. }) {
                    bump_reconcile_gen(&mut reconcile_gens, &hub_id);
                }
                apply_connection_state(&mut connected_hubs, &engine, &hub_id, &state);
            }
            HubEvent::Envelope { hub_id, envelope } => {
                for payload in engine.process_envelope(&hub_id, &envelope) {
                    deliver(payload, "原生系统通知发送失败").await;
                }
            }
            HubEvent::StreamLagged { hub_id, latest_seq } => {
                engine.on_stream_resync(&hub_id, latest_seq);
                spawn_pending_reconcile(&mut reconcile_tasks, &mut reconcile_gens, &owner, hub_id);
            }
        }
    }
    reconcile_tasks.abort_all();
}

fn effective_session_id<'a>(envelope_sid: Option<&'a str>, event: &'a Event) -> Option<&'a str> {
    envelope_sid
        .filter(|sid| !sid.trim().is_empty())
        .or_else(|| match event {
            Event::ApprovalRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.as_str())
            }
            Event::QuestionRequested { request } if !request.session_id.trim().is_empty() => {
                Some(request.session_id.as_str())
            }
            Event::SessionUpdated { session } if !session.id.trim().is_empty() => {
                Some(session.id.as_str())
            }
            _ => None,
        })
}

/// 系统通知只显示与 Link 一致的短文案，不把原始诊断信息送到锁屏。
fn error_text(code: mesh_protocol::ErrorCode) -> &'static str {
    use mesh_protocol::ErrorCode;
    match code {
        ErrorCode::Unauthorized => "本 Link 的凭证已失效，请重新配对",
        ErrorCode::Forbidden => "本 Link 没有权限执行此操作",
        ErrorCode::ProtocolMismatch => "Hub 与本 Link 版本不一致，请把两端更新到同一版本",
        ErrorCode::Unsupported => "当前 Hub 版本不支持该操作，请更新 Hub",
        ErrorCode::PairingCodeInvalid => "配对码无效或已被使用",
        ErrorCode::PairingCodeExpired => "配对码已过期，请重新生成",
        ErrorCode::PairingCodeLimit => "待使用的配对码太多，请稍后再生成",
        ErrorCode::NotFound => "内容不存在或已被删除",
        ErrorCode::SessionArchived => "会话已归档",
        ErrorCode::SessionBusy => "会话正在生成，请稍后再试",
        ErrorCode::RateLimited => "请求过于频繁，请稍后重试",
        ErrorCode::SessionIdle => "当前没有正在生成的回答",
        ErrorCode::PathNotFound => "目录或文件不存在",
        ErrorCode::ProviderUnavailable => "Agent 暂时不可用",
        ErrorCode::TurnFailed => "本轮执行失败",
        ErrorCode::AgentConnection => "Agent 的 API 连接中断",
        ErrorCode::AgentExited => "Agent 进程意外退出",
        ErrorCode::InvalidInput => "输入内容无效",
        ErrorCode::Storage => "Hub 数据读写失败",
        ErrorCode::Workspace => "Hub 工作区操作失败",
        ErrorCode::FileAccessDenied => "文件预览受限",
        ErrorCode::BrowserConnection => "网页连接失败",
        ErrorCode::HubNotFound => "本 Link 没有保存该 Hub",
        ErrorCode::Disconnected => "Hub 未连接",
        ErrorCode::Timeout => "请求超时",
        ErrorCode::Transport => "无法连接 Hub",
        ErrorCode::HubKeyMismatch => "Hub 公钥指纹与配对记录不匹配，请确认安全后重新配对",
        ErrorCode::HubStore => "Hub 列表读写失败",
        ErrorCode::LocalHubStartFailed => "Hub 启动失败",
        ErrorCode::Unknown => "操作失败",
    }
}

#[cfg(test)]
mod click_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod connection_tests;
