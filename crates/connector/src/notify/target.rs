//! 系统通知点击定位目标、严格 ID 校验、有界通知映射表与单槽点击分发器。
//!
//! 桌面端与移动端共用同一份白名单契约与校验规则，绝不嵌入正文、私有路径或凭据。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::state::RequestKey;

/// 写入通知插件 `extra` 的导航目标键名（仅含白名单定位 ID）。
pub const EXTRA_TARGET_KEY: &str = "meshTarget";
/// 系统通知主体点击动作标识。
pub const TAP_ACTION_ID: &str = "tap";

const MAX_ID_LEN: usize = 256;
const MAX_SENT_TARGETS: usize = 32;
/// 单个客户端在系统通知栏最多同时保留的提醒卡片数（同会话覆盖，超限先淘汰最旧的普通完成提醒）。
pub const MAX_VISIBLE_NOTIFICATIONS: usize = 5;
/// 避开 `0`、`i32::MIN`（插件无通知哨兵）及 Android `KeepAliveService` 固定通知 ID `41001`。
pub const FIRST_NOTIFICATION_ID: i32 = 50_000;

/// 通知定位类型（全小写序列化，与前后端 `NotifyTarget.kind` 契约一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyTargetKind {
    Done,
    Failed,
    Approval,
    Question,
}

/// 通知点击定位目标（camelCase，仅含真实定位 ID，不含正文/路径/凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyTarget {
    pub hub_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub kind: NotifyTargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 统一 ID 清洗：先拒绝任何控制字符，再裁剪首尾空格并拒绝空串、超长（>256 字节）与中间空白。
fn sanitize_id(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_LEN || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

impl NotifyTarget {
    /// 构造规范化后的定位目标：`hub_id` 非法返回 `None`，并保证 `turnId`/`requestId` 与 `kind`、真实 `sessionId` 一致。
    pub fn new(
        hub_id: &str,
        session_id: Option<&str>,
        kind: NotifyTargetKind,
        turn_id: Option<&str>,
        request_id: Option<&str>,
    ) -> Option<Self> {
        let hub_id = sanitize_id(hub_id)?;
        let session_id = session_id.and_then(sanitize_id);
        let turn_id = (matches!(kind, NotifyTargetKind::Done | NotifyTargetKind::Failed)
            && session_id.is_some())
        .then(|| turn_id.and_then(sanitize_id))
        .flatten();
        let request_id = (matches!(
            kind,
            NotifyTargetKind::Approval | NotifyTargetKind::Question
        ) && session_id.is_some())
        .then(|| request_id.and_then(sanitize_id))
        .flatten();
        Some(Self {
            hub_id,
            session_id,
            kind,
            turn_id,
            request_id,
        })
    }

    /// 构造仅到 Hub 层的汇总定位目标（用于多条补齐汇总，不伪造会话、轮次或请求 ID）。
    pub fn hub_summary(hub_id: &str, kind: NotifyTargetKind) -> Option<Self> {
        Self::new(hub_id, None, kind, None, None)
    }

    /// 清洗并校验已反序列化的目标，非法时返回 `None`。
    pub fn sanitize(self) -> Option<Self> {
        Self::new(
            &self.hub_id,
            self.session_id.as_deref(),
            self.kind,
            self.turn_id.as_deref(),
            self.request_id.as_deref(),
        )
    }

    /// 校验后编码为插件 `extra` JSON 载荷；非法目标返回 `None` 以退化为普通通知。
    pub fn into_extra_value(self) -> Option<Value> {
        serde_json::to_value(self.sanitize()?).ok()
    }

    /// 从插件 `extra[EXTRA_TARGET_KEY]` 白名单解析并清洗目标，忽略任意多余键。
    pub fn from_extra_value(value: &Value) -> Option<Self> {
        serde_json::from_value::<Self>(value.clone())
            .ok()
            .and_then(Self::sanitize)
    }
}

/// 线程安全的单槽通知点击转发器：维护 `ready` 就绪位与单条 `pending` 目标，保证启动/重载期与运行态互斥消费。
#[derive(Default)]
pub struct NotificationRelay {
    state: Mutex<(bool, Option<NotifyTarget>)>,
}

impl NotificationRelay {
    fn lock(&self) -> MutexGuard<'_, (bool, Option<NotifyTarget>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 窗口销毁或 WebView 重载时复位就绪位，使重建前到达的点击进入 `pending`。
    pub fn mark_not_ready(&self) {
        self.lock().0 = false;
    }

    /// 前端显式认领并清空暂存目标，同时标记前端已就绪；二次调用返回 `None`。
    pub fn take_pending(&self) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        guard.0 = true;
        guard.1.take()
    }

    /// 路由一次已校验点击：就绪且前端存活时清空残留并直接返回供实时 `emit`，否则写入单条 `pending`。
    pub fn route(&self, target: NotifyTarget, live_available: bool) -> Option<NotifyTarget> {
        let mut guard = self.lock();
        if !live_available {
            guard.0 = false;
        }
        if guard.0 {
            guard.1 = None;
            Some(target)
        } else {
            guard.1 = Some(target);
            None
        }
    }

    /// 单次实时 `emit` 失败时的回存兜底：写入单槽 `pending` 供重载认领，且不复位 `ready`，避免阻断后续实时点击。
    pub fn stash_failed_emit(&self, target: NotifyTarget) {
        self.lock().1 = Some(target);
    }

    /// 移除 Hub 时清理归属该 Hub 的待消费目标，防止跨 Hub 或重配后残留误跳转。
    pub fn clear_hub(&self, hub_id: &str) {
        let mut guard = self.lock();
        if guard.1.as_ref().is_some_and(|t| t.hub_id == hub_id) {
            guard.1 = None;
        }
    }
}

#[derive(Debug)]
struct SentEntry {
    id: i32,
    target: NotifyTarget,
    /// 当前是否仍在系统通知栏展示；撤回后置 `false` 不再计入 5 条展示上限，同时短暂保留映射防止指尖点中竞态丢失导航。
    visible: bool,
    /// 区分真正的 `hub_summary` 汇总槽与空 `session_id` 单条决策槽，杜绝二者互相覆盖冲突。
    is_summary: bool,
    /// 仅 `hub_summary` 汇总槽使用：跟踪关联的 `(session_id, request_id) -> is_question`，全解后自动撤回汇总卡片。
    summary_keys: HashMap<RequestKey, bool>,
}

/// 单队列有界 `notification_id -> NotifyTarget` 槽位表：
/// - 同 `(hub_id, session_id)` 复用原通知 ID 原地覆盖，彻底消除同会话堆叠；
/// - 可见提醒严格封顶 [`MAX_VISIBLE_NOTIFICATIONS`] 条，超限时优先淘汰最旧的普通完成/失败提醒；
/// - 弥补 Android `PendingIntent` 未序列化 `extra` 的缺陷，冷杀重启后自然为空并安全退化。
#[derive(Debug)]
pub(super) struct SentTargetRing {
    next_id: i32,
    entries: VecDeque<SentEntry>,
}

impl Default for SentTargetRing {
    fn default() -> Self {
        Self {
            next_id: FIRST_NOTIFICATION_ID,
            entries: VecDeque::new(),
        }
    }
}

impl SentTargetRing {
    fn is_informational(kind: NotifyTargetKind) -> bool {
        matches!(kind, NotifyTargetKind::Done | NotifyTargetKind::Failed)
    }

    fn visible_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.visible).count()
    }

    /// 登记或原地覆盖一条通知目标，返回 `Some((通知 ID, 超限需撤回旧 ID))`；
    /// 若为 `hub_summary` 且关联 `summary_keys` 为空，返回 `None` 跳过登记。
    pub(super) fn register(
        &mut self,
        target: NotifyTarget,
        summary_keys: Option<HashMap<RequestKey, bool>>,
        mut keep_existing_summary_key: impl FnMut(&RequestKey) -> bool,
    ) -> Option<(i32, Vec<i32>)> {
        // 禁止用普通完成/失败提醒（Done/Failed）降级覆写同会话未决决策槽（Approval/Question）。
        let incoming_info = Self::is_informational(target.kind);
        let is_summary = !incoming_info && summary_keys.is_some();
        let incoming_keys = summary_keys.unwrap_or_default();
        if is_summary && incoming_keys.is_empty() {
            return None;
        }
        // `hub_summary` 仅与同 Hub 汇总槽复用，空 `session_id` 单条决策绝不与汇总槽冲突。
        let same_slot = |entry: &SentEntry| {
            entry.visible
                && entry.is_summary == is_summary
                && entry.target.hub_id == target.hub_id
                && (is_summary
                    || (target.session_id.is_some()
                        && entry.target.session_id == target.session_id))
        };
        let reusable = if incoming_info {
            self.entries
                .iter()
                .position(|entry| same_slot(entry) && Self::is_informational(entry.target.kind))
        } else {
            self.entries
                .iter()
                .position(|entry| same_slot(entry) && !Self::is_informational(entry.target.kind))
                .or_else(|| self.entries.iter().position(same_slot))
        };
        if let Some(pos) = reusable
            && let Some(mut existing) = self.entries.remove(pos)
        {
            existing.target = target;
            existing.visible = true;
            if is_summary {
                existing
                    .summary_keys
                    .retain(|k, _| keep_existing_summary_key(k));
                existing.summary_keys.extend(incoming_keys);
            } else {
                existing.summary_keys.clear();
            }
            let reused_id = existing.id;
            self.entries.push_back(existing);
            return Some((reused_id, Vec::new()));
        }

        let id = self.next_id;
        self.next_id = if id >= i32::MAX - 1 {
            FIRST_NOTIFICATION_ID
        } else {
            id + 1
        };
        self.entries.push_back(SentEntry {
            id,
            target,
            visible: true,
            is_summary,
            summary_keys: if is_summary {
                incoming_keys
            } else {
                HashMap::new()
            },
        });

        let mut evicted = Vec::new();
        while self.visible_count() > MAX_VISIBLE_NOTIFICATIONS {
            let victim = self
                .entries
                .iter()
                .position(|entry| entry.visible && Self::is_informational(entry.target.kind))
                .or_else(|| self.entries.iter().position(|entry| entry.visible));
            let Some(pos) = victim else { break };
            if let Some(entry) = self.entries.get_mut(pos) {
                entry.visible = false;
                evicted.push(entry.id);
            }
        }

        while self.entries.len() > MAX_SENT_TARGETS {
            if let Some(pos) = self.entries.iter().position(|entry| !entry.visible) {
                self.entries.remove(pos);
            } else {
                self.entries.pop_front();
            }
        }
        Some((id, evicted))
    }

    pub(super) fn take(&mut self, id: i32) -> Option<NotifyTarget> {
        let pos = self.entries.iter().position(|entry| entry.id == id)?;
        self.entries.remove(pos).map(|entry| entry.target)
    }

    pub(super) fn remove(&mut self, id: i32) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            self.entries.remove(pos);
        }
    }

    /// 移除指定 Hub 的全部点击映射，并返回仍在系统通知栏展示的旧 ID 列表以便同步撤回。
    pub(super) fn remove_hub(&mut self, hub_id: &str) -> Vec<i32> {
        let ids = self
            .entries
            .iter()
            .filter(|entry| entry.visible && entry.target.hub_id == hub_id)
            .map(|entry| entry.id)
            .collect();
        self.entries.retain(|entry| entry.target.hub_id != hub_id);
        ids
    }

    /// 撤回指定会话当前展示的通知并返回其 ID（保留短时点击映射防指尖竞态）；
    /// 若某 `hub_summary` 汇总槽关联的请求全部归属该会话，一并自动撤回。
    pub(super) fn dismiss_session(&mut self, hub_id: &str, session_id: &str) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible || entry.target.hub_id != hub_id {
                continue;
            }
            if entry.target.session_id.as_deref() == Some(session_id) {
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                entry
                    .summary_keys
                    .retain(|(sid, _), _| sid.as_deref() != Some(session_id));
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                }
            }
        }
        ids
    }

    /// 撤回已解决审批/提问对应的展示通知并返回其 ID；同时从 `hub_summary` 汇总槽摘除该请求并在全解后自动撤回。
    pub(super) fn dismiss_request(
        &mut self,
        hub_id: &str,
        session_id: Option<&str>,
        request_id: &str,
    ) -> Vec<i32> {
        let clean = request_id.trim();
        if clean.is_empty() {
            return Vec::new();
        }
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible
                || entry.target.hub_id != hub_id
                || !matches!(
                    entry.target.kind,
                    NotifyTargetKind::Approval | NotifyTargetKind::Question
                )
            {
                continue;
            }
            if entry.target.request_id.as_deref() == Some(clean)
                && session_id.is_none_or(|sid| entry.target.session_id.as_deref() == Some(sid))
            {
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                entry.summary_keys.retain(|(sid, id), _| {
                    id != clean || (session_id.is_some() && sid.as_deref() != session_id)
                });
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                }
            }
        }
        ids
    }

    /// 回合结束或中断时撤回该会话残留的审批/提问通知（含 `hub_summary` 关联请求全清时的自动撤回）。
    pub(super) fn dismiss_session_decisions(
        &mut self,
        hub_id: &str,
        session_id: &str,
        include_questions: bool,
    ) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible || entry.target.hub_id != hub_id {
                continue;
            }
            let match_kind = entry.target.kind == NotifyTargetKind::Approval
                || (include_questions && entry.target.kind == NotifyTargetKind::Question);
            if match_kind && entry.target.session_id.as_deref() == Some(session_id) {
                entry.visible = false;
                ids.push(entry.id);
            } else if entry.is_summary && !entry.summary_keys.is_empty() {
                entry.summary_keys.retain(|(sid, _), &mut is_question| {
                    sid.as_deref() != Some(session_id) || (!include_questions && is_question)
                });
                if entry.summary_keys.is_empty() {
                    entry.visible = false;
                    ids.push(entry.id);
                }
            }
        }
        ids
    }

    /// 撤回指定会话当前展示的普通完成/失败提醒（保留该会话尚未处理的审批与提问）。
    pub(super) fn dismiss_session_informational(
        &mut self,
        hub_id: &str,
        session_id: &str,
    ) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if entry.visible
                && Self::is_informational(entry.target.kind)
                && entry.target.hub_id == hub_id
                && entry.target.session_id.as_deref() == Some(session_id)
            {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        ids
    }

    /// 撤回指定 Hub 中已从 `ListPending` 快照消失的决策通知（审批/提问与空快照时的汇总槽），
    /// 返回 `(待撤回通知 ID 列表, 消失的 (session_id, request_id) 列表)`。
    pub(super) fn dismiss_stale_decisions(
        &mut self,
        hub_id: &str,
        live_keys: &HashSet<(Option<String>, String)>,
    ) -> (Vec<i32>, Vec<(Option<String>, String)>) {
        let mut ids = Vec::new();
        let mut vanished = Vec::new();
        for entry in &mut self.entries {
            if !entry.visible
                || entry.target.hub_id != hub_id
                || Self::is_informational(entry.target.kind)
            {
                continue;
            }
            let stale = match entry.target.request_id.as_deref() {
                Some(req_id) => {
                    let still_live = super::state::is_key_live(
                        live_keys,
                        entry.target.session_id.as_deref(),
                        req_id,
                    );
                    if !still_live {
                        vanished.push((entry.target.session_id.clone(), req_id.to_owned()));
                    }
                    !still_live
                }
                None if entry.is_summary => {
                    entry.summary_keys.retain(|(sid, id), _| {
                        let still_live = super::state::is_key_live(live_keys, sid.as_deref(), id);
                        if !still_live {
                            vanished.push((sid.clone(), id.clone()));
                        }
                        still_live
                    });
                    entry.summary_keys.is_empty()
                }
                None => live_keys.is_empty(),
            };
            if stale {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        (ids, vanished)
    }

    /// 应用回到前台时一键撤回全部历史普通完成/失败提醒（保留其他会话尚未处理的审批与提问）。
    pub(super) fn dismiss_informational(&mut self) -> Vec<i32> {
        let mut ids = Vec::new();
        for entry in &mut self.entries {
            if entry.visible && Self::is_informational(entry.target.kind) {
                entry.visible = false;
                ids.push(entry.id);
            }
        }
        ids
    }
}
