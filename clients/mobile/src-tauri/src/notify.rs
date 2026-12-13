//! 移动端原生系统通知引擎：直接消费 `HubPool` 实时事件并触发系统通知，不经过 WebView JS，
//! 彻底解决 Android/iOS 应用切到后台后 WebView 冻结导致漏通知或延迟补弹的问题。

mod state;
mod target;

use std::collections::BTreeMap;
use std::sync::Mutex;

use mesh_protocol::{Event, EventEnvelope, Reply};
use serde::Deserialize;
use tauri::AppHandle;
use tauri_plugin_notification::{ActionPerformed, ActiveNotification, NotificationExt};

use self::state::HubNotifyState;
use self::target::SentTargetRing;
pub use self::target::{NotifyKind, NotifyTarget};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationPayload {
    title: String,
    body: String,
    target: Option<NotifyTarget>,
}

#[derive(Default)]
struct ClickState {
    sent_targets: SentTargetRing,
    pending_target: Option<NotifyTarget>,
    frontend_ready: bool,
}

/// 移动端原生通知状态（按 Hub 隔离会话归属、标题、补齐窗口、点击定位映射与事件去重，纯内存、零额外 RPC）。
#[derive(Default)]
pub struct MobileNotifier {
    prefs: Mutex<NotifyPrefs>,
    hubs: Mutex<BTreeMap<String, HubNotifyState>>,
    click: Mutex<ClickState>,
}

impl MobileNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// 同步前端通知开关。
    pub fn set_prefs(&self, prefs: NotifyPrefs) {
        if let Ok(mut guard) = self.prefs.lock() {
            *guard = prefs;
        }
    }

    /// 连接就绪时同步游标：若检测到 Hub 建库重置（序号倒退）则复位该 Hub 全部状态，并标记补齐抑制窗口。
    pub fn on_connected(&self, hub_id: &str, latest_seq: u64) {
        let Ok(mut hubs) = self.hubs.lock() else {
            return;
        };
        hubs.entry(hub_id.to_owned())
            .or_default()
            .on_connected(latest_seq);
    }

    /// 移除 Hub 时彻底清理该 Hub 的缓存状态、已发通知目标映射与冷启动暂存目标，防止跨 Hub 残留。
    pub fn clear_hub(&self, hub_id: &str) {
        if let Ok(mut hubs) = self.hubs.lock() {
            hubs.remove(hub_id);
        }
        if let Ok(mut click) = self.click.lock() {
            click.sent_targets.remove_hub(hub_id);
            if click
                .pending_target
                .as_ref()
                .is_some_and(|target| target.hub_id == hub_id)
            {
                click.pending_target = None;
            }
        }
    }

    /// WebView 开始加载或重载时标记前端尚未就绪，确保就绪前到达的通知点击写入单条暂存槽。
    pub fn mark_frontend_loading(&self) {
        if let Ok(mut click) = self.click.lock() {
            click.frontend_ready = false;
        }
    }

    /// 前端就绪后认领并清空冷启动暂存的通知目标；若暂存期间对应请求已解决，自动退化去掉 `requestId`。
    pub fn take_pending_target(&self) -> Option<NotifyTarget> {
        let pending = {
            let Ok(mut click) = self.click.lock() else {
                return None;
            };
            click.frontend_ready = true;
            click.pending_target.take()
        }?;
        Some(self.degrade_resolved_request(pending))
    }

    /// 消费插件上报的通知动作：仅放行 `tap`，绝不自动批准或执行命令。
    /// 安全边界：仅信任进程内 `sent_targets` 登记且未消费的真实通知 ID，绝不采信导出 Activity Intent
    /// 自带 `extra` 覆写目标、跨 Hub 引导或重放已消费 ID；冷杀后映射为空则安全退化。
    /// 单一消费：前端未就绪时仅写入 `pending_target` 并返回 `None`；前端已就绪时仅返回 `Some(target)` 供实时转发。
    pub fn handle_action_performed<F>(
        &self,
        performed: &ActionPerformed,
        has_hub: F,
    ) -> Option<NotifyTarget>
    where
        F: Fn(&str) -> bool,
    {
        let notif_id = performed.notification().map(ActiveNotification::id);
        self.resolve_click(performed.action_id(), notif_id, has_hub)
    }

    /// 实时 `emit` 失败时的回存兜底：写入单槽 `pending_target` 供重载认领，且不复位 `frontend_ready`，避免后续点击卡死。
    pub fn stash_failed_emit(&self, target: NotifyTarget) {
        if let Ok(mut click) = self.click.lock() {
            click.pending_target = Some(target);
        }
    }

    fn resolve_click<F>(
        &self,
        action_id: &str,
        notif_id: Option<i32>,
        has_hub: F,
    ) -> Option<NotifyTarget>
    where
        F: Fn(&str) -> bool,
    {
        if action_id != "tap" {
            return None;
        }
        let raw_target = {
            let Ok(mut click) = self.click.lock() else {
                return None;
            };
            notif_id.and_then(|id| click.sent_targets.take(id))
        }?;
        if !has_hub(&raw_target.hub_id) {
            return None;
        }
        let target = self.degrade_resolved_request(raw_target);
        let Ok(mut click) = self.click.lock() else {
            return None;
        };
        if !click.frontend_ready {
            click.pending_target = Some(target);
            return None;
        }
        // 已进入实时分发路径，清掉可能残留的失败兜底槽，保证单一消费。
        click.pending_target = None;
        Some(target)
    }

    fn degrade_resolved_request(&self, mut target: NotifyTarget) -> NotifyTarget {
        if !matches!(target.kind, NotifyKind::Approval | NotifyKind::Question) {
            return target;
        }
        let Some(request_id) = target.request_id.as_deref() else {
            return target;
        };
        let resolved = self
            .hubs
            .lock()
            .ok()
            .and_then(|hubs| {
                hubs.get(&target.hub_id).map(|state| {
                    state.is_request_resolved(target.session_id.as_deref(), request_id)
                })
            })
            .unwrap_or(false);
        if resolved {
            target.request_id = None;
        }
        target
    }

    fn register_sent_target(&self, target: NotifyTarget) -> Option<i32> {
        self.click
            .lock()
            .ok()
            .map(|mut click| click.sent_targets.register(target))
    }

    fn unregister_sent_target(&self, id: i32) {
        if let Ok(mut click) = self.click.lock() {
            click.sent_targets.remove(id);
        }
    }

    fn deliver_notification(&self, app: &AppHandle, payload: NotificationPayload, context: &str) {
        let notif_id = payload
            .target
            .as_ref()
            .and_then(|target| self.register_sent_target(target.clone()));
        if !show_notification(app, notif_id, payload, context)
            && let Some(id) = notif_id
        {
            self.unregister_sent_target(id);
        }
    }

    /// 从常规 RPC 返回中被动缓存会话标题与真实归属（`parent_id`），用于协作降噪与友好标题展示。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        let Ok(mut hubs) = self.hubs.lock() else {
            return;
        };
        let state = hubs.entry(hub_id.to_owned()).or_default();
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    state.record_session(session, None);
                }
            }
            Reply::Session(session) => {
                state.record_session(session, None);
            }
            Reply::SessionDetail {
                session,
                queue,
                collab,
                ..
            } => {
                state.record_session(session, None);
                state.record_queue(Some(&session.id), !session.archived && !queue.is_empty());
                for child in collab {
                    state.record_collab_child(&session.id, child);
                }
            }
            Reply::Events { events, .. } => {
                for envelope in events {
                    if let Event::SessionUpdated { session } = &envelope.event {
                        state.record_session(session, Some(envelope.seq));
                    }
                }
            }
            _ => {}
        }
    }

    /// 在 Rust 原生线程直接消费实时事件：按 Hub 隔离归属与去重，抑制协作与补齐噪声并发送系统通知。
    pub fn handle_envelope(&self, app: &AppHandle, hub_id: &str, envelope: &EventEnvelope) {
        for payload in self.process_envelope(hub_id, envelope) {
            self.deliver_notification(app, payload, "移动端原生系统通知发送失败");
        }
    }

    /// 广播通道溢出跳帧时结算所有未完结补齐窗口，防止目标 seq 被跳过导致待审批汇总永不触发。
    pub fn flush_all_catchups(&self, app: &AppHandle) {
        for payload in self.drain_catchups() {
            self.deliver_notification(app, payload, "移动端补齐汇总通知发送失败");
        }
    }

    pub(crate) fn process_envelope(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> Vec<NotificationPayload> {
        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        let Ok(mut hubs) = self.hubs.lock() else {
            return Vec::new();
        };
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let mut out = Vec::new();

        // `seq == 0` 为工作区瞬态流式帧，不推进序号、不关闭补齐窗口、不触发系统通知。
        if envelope.seq == 0 || envelope.seq <= state.last_seen_seq {
            return out;
        }

        let sid = effective_session_id(envelope.session_id.as_deref(), &envelope.event);

        if let Some(target_seq) = state.catchup_until {
            if envelope.seq <= target_seq {
                state.last_seen_seq = envelope.seq;
                if let Event::SessionUpdated { session } = &envelope.event {
                    state.record_session(session, Some(envelope.seq));
                }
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

        state.last_seen_seq = envelope.seq;
        if let Event::SessionUpdated { session } = &envelope.event {
            state.record_session(session, Some(envelope.seq));
        }
        if let Some(payload) = state.handle_live_event(hub_id, prefs, sid, &envelope.event) {
            out.push(payload);
        }
        out
    }

    fn drain_catchups(&self) -> Vec<NotificationPayload> {
        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        let Ok(mut hubs) = self.hubs.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (hub_id, state) in hubs.iter_mut() {
            if state.catchup_until.is_some()
                && let Some(summary) = state.finish_catchup(hub_id, prefs)
            {
                out.push(summary);
            }
        }
        out
    }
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

fn show_notification(
    app: &AppHandle,
    notif_id: Option<i32>,
    payload: NotificationPayload,
    context: &str,
) -> bool {
    let mut builder = app
        .notification()
        .builder()
        .title(payload.title)
        .body(payload.body)
        .auto_cancel();
    if let Some(id) = notif_id {
        builder = builder.id(id);
    }
    if let Some(ref target) = payload.target {
        for (key, value) in target.extra_entries() {
            builder = builder.extra(key, value);
        }
    }
    match builder.show() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("{context}: {err}");
            false
        }
    }
}

#[cfg(test)]
mod click_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod detail_tests {
    use mesh_protocol::{
        CollabChild, Event, EventEnvelope, PermissionMode, ProviderKind, QueuedMessage, Reply,
        Session, SessionStatus,
    };

    use super::MobileNotifier;

    fn make_session(id: &str, title: &str, parent_id: Option<&str>) -> Session {
        Session {
            id: id.into(),
            title: title.into(),
            provider: ProviderKind::Codex,
            model: "gpt-5.4".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_profiles: None,
            handoff_after_seq: None,
            cwd: None,
            permission: PermissionMode::Auto,
            status: SessionStatus::Running,
            external_id: None,
            parent_id: parent_id.map(str::to_owned),
            archived: false,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            process_alive: true,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn done_env(seq: u64, sid: &str, turn_id: &str) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: seq as i64 * 1000,
            session_id: Some(sid.into()),
            event: Event::TurnFinished {
                turn_id: turn_id.into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                external_id: None,
                usage: None,
            },
        }
    }

    #[test]
    fn session_detail_populates_queue_and_active_collab_children() {
        let n = MobileNotifier::new();
        let parent = make_session("p1", "主会话", None);
        n.observe_reply(
            "h1",
            &Reply::SessionDetail {
                session: Box::new(parent.clone()),
                events: Vec::new(),
                has_more: false,
                queue: vec![QueuedMessage {
                    id: "q1".into(),
                    text: "继续".into(),
                    images: Vec::new(),
                    queued_at: 1,
                }],
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
                stats: None,
                collab: vec![CollabChild {
                    child_id: "c1".into(),
                    title: "子调研".into(),
                    provider: ProviderKind::Codex,
                    model: "gpt-5.4".into(),
                    status: SessionStatus::Running,
                    detached: false,
                    archived: false,
                    turns: Vec::new(),
                }],
            },
        );

        assert!(
            n.process_envelope("h1", &done_env(1, "p1", "t1"))
                .is_empty(),
            "SessionDetail 已有队列项与运行中协作时不得早报完成"
        );
        assert!(
            n.process_envelope("h1", &done_env(2, "c1", "ct1"))
                .is_empty(),
            "SessionDetail 中的附着协作子会话完成不得单独弹系统通知"
        );

        // 队列清空且协作子会话结束后恢复父完成提醒。
        n.observe_reply(
            "h1",
            &Reply::SessionDetail {
                session: Box::new(parent),
                events: Vec::new(),
                has_more: false,
                queue: Vec::new(),
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
                stats: None,
                collab: vec![CollabChild {
                    child_id: "c1".into(),
                    title: "子调研".into(),
                    provider: ProviderKind::Codex,
                    model: "gpt-5.4".into(),
                    status: SessionStatus::Idle,
                    detached: false,
                    archived: false,
                    turns: Vec::new(),
                }],
            },
        );
        let fired = n.process_envelope("h1", &done_env(3, "p1", "t2"));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].title, "主会话");
        assert_eq!(fired[0].body, "已完成");
    }
}
