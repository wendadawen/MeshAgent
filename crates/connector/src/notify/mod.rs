//! 跨平台系统通知核心引擎（桌面端与移动端共享）。
//!
//! 统一封装：
//! - 通知点击定位目标与白名单 ID 校验（[`NotifyTarget`]、[`NotifyTargetKind`]）；
//! - 启动/重载期与运行态互斥的单槽点击状态机（[`NotificationRelay`]）；
//! - 按 Hub 隔离的实时事件通知决策、协作/排队降噪、补齐窗口汇总与有界去重（[`NotifyEngine`]）。

mod state;
mod target;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mesh_protocol::{Event, EventEnvelope, Reply};
use serde::Deserialize;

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

    /// 广播 `Lagged` 后对账在线 Hub 游标：新上线或检测到清库重建（序号倒退）时立即复位并同步。
    pub fn reconcile_connected(&self, hub_id: &str, latest_seq: u64, was_connected: bool) {
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        if !was_connected || state.last_seen_seq > latest_seq {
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
            _ => {}
        }
    }

    /// 消费单条实时事件：按 Hub 隔离归属与去重，抑制协作/排队/补齐噪声，返回待展示的通知载荷列表。
    pub fn process_envelope(
        &self,
        hub_id: &str,
        envelope: &EventEnvelope,
    ) -> Vec<NotificationPayload> {
        let prefs = *lock_unpoisoned(&self.prefs);
        let mut hubs = lock_unpoisoned(&self.hubs);
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let mut out = Vec::new();

        // `seq == 0` 为工作区瞬态流式帧，不推进序号、不关闭补齐窗口、不触发系统通知。
        if envelope.seq == 0 || envelope.seq <= state.last_seen_seq {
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

/// 跟踪已连接集合：仅在真正从断开/重连切到已连接时触发 `on_connected`，避免心跳刷新清空补齐窗口。
pub fn apply_connection_state(
    connected_hubs: &mut HashSet<String>,
    engine: &NotifyEngine,
    hub_id: &str,
    state: &ConnectionState,
) {
    match state {
        ConnectionState::Connected { latest_seq, .. } => {
            if connected_hubs.insert(hub_id.to_owned()) {
                engine.on_connected(hub_id, *latest_seq);
            }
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

/// 独立的原生通知消费者循环：订阅 `HubPool` 并经由 `NotifyEngine` 产出通知载荷交由平台层展示。
pub async fn run_notify_consumer<F>(pool: Arc<HubPool>, engine: Arc<NotifyEngine>, mut deliver: F)
where
    F: FnMut(NotificationPayload, &'static str) + Send,
{
    let mut rx = pool.subscribe();
    let mut connected_hubs: HashSet<String> = HashSet::new();
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    skipped,
                    "原生通知事件流滞后，结算已暂存补齐通知并按快照对账连接态"
                );
                for payload in engine.drain_catchups() {
                    deliver(payload, "补齐汇总通知发送失败");
                }
                let snapshots = pool.snapshot_states();
                reconcile_connection_states(&mut connected_hubs, &engine, &snapshots);
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        match event {
            HubEvent::StateChanged { hub_id, state } => {
                apply_connection_state(&mut connected_hubs, &engine, &hub_id, &state);
            }
            HubEvent::Envelope { hub_id, envelope } => {
                for payload in engine.process_envelope(&hub_id, &envelope) {
                    deliver(payload, "原生系统通知发送失败");
                }
            }
        }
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

#[cfg(test)]
mod click_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod connection_tests {
    use std::collections::HashSet;

    use mesh_protocol::{
        CollabChild, ProviderKind, QueuedMessage, Reply, ServerInfo, SessionStatus,
    };

    use crate::traits::{ConnectionState, ConnectionVia};

    use super::tests::{finish, note, send, session};
    use super::{
        NotifyEngine, apply_connection_state, reconcile_connection_states, run_notify_consumer,
    };

    fn connected(latest_seq: u64) -> ConnectionState {
        ConnectionState::Connected {
            server: ServerInfo {
                node_id: "h1".into(),
                name: "Mac".into(),
                version: "0.6.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/server.log".into(),
            },
            link: None,
            latest_seq,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
        }
    }

    #[test]
    fn connecting_transition_rearms_catchup_and_handles_hub_reset_without_breaking_heartbeat() {
        let engine = NotifyEngine::new();
        let mut connected_hubs = HashSet::new();

        apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(10));
        assert_eq!(
            send(
                &engine,
                "h1",
                11,
                Some("s1"),
                finish("t1", true, false, None)
            )
            .len(),
            1
        );

        // 心跳刷新重复推 Connected 不得重新开启补齐窗口。
        apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(20));
        assert_eq!(
            send(
                &engine,
                "h1",
                12,
                Some("s1"),
                finish("t2", true, false, None)
            )
            .len(),
            1
        );

        // 修改网络配置重建连接时，经 Connecting -> Connected 必须重装补齐窗口。
        apply_connection_state(
            &mut connected_hubs,
            &engine,
            "h1",
            &ConnectionState::Connecting,
        );
        apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(20));
        assert!(
            send(
                &engine,
                "h1",
                15,
                Some("s1"),
                finish("t-old", true, false, None)
            )
            .is_empty()
        );
        assert_eq!(
            send(
                &engine,
                "h1",
                21,
                Some("s1"),
                finish("t-live", true, false, None)
            )
            .len(),
            1
        );

        // Hub 重建后序号倒退，经 Connecting -> Connected 必须复位游标，不能永久静音。
        apply_connection_state(
            &mut connected_hubs,
            &engine,
            "h1",
            &ConnectionState::Connecting,
        );
        apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(3));
        assert_eq!(
            send(
                &engine,
                "h1",
                4,
                Some("s1"),
                finish("t-reset", true, false, None)
            )
            .len(),
            1
        );
    }

    #[test]
    fn session_detail_populates_queue_and_active_collab_children() {
        let n = NotifyEngine::new();
        let parent = session("p1", "主会话", None);
        let detail = |queue, child_status| Reply::SessionDetail {
            session: Box::new(parent.clone()),
            events: Vec::new(),
            has_more: false,
            queue,
            pending_approvals: Vec::new(),
            pending_questions: Vec::new(),
            stats: None,
            collab: vec![CollabChild {
                child_id: "c1".into(),
                title: "子调研".into(),
                provider: ProviderKind::Codex,
                model: "gpt-5.4".into(),
                status: child_status,
                archived: false,
                turns: Vec::new(),
            }],
        };
        n.observe_reply(
            "h1",
            &detail(
                vec![QueuedMessage {
                    id: "q1".into(),
                    text: "继续".into(),
                    images: Vec::new(),
                    queued_at: 1,
                }],
                SessionStatus::Running,
            ),
        );
        assert!(send(&n, "h1", 1, Some("p1"), finish("t1", true, false, None)).is_empty());
        assert!(send(&n, "h1", 2, Some("c1"), finish("ct1", true, false, None)).is_empty());

        n.observe_reply("h1", &detail(Vec::new(), SessionStatus::Idle));
        assert_eq!(
            send(&n, "h1", 3, Some("p1"), finish("t2", true, false, None)),
            vec![note("主会话", "已完成")]
        );
    }

    #[tokio::test]
    async fn lagged_consumer_reconciles_db_reset_and_disconnected_hubs() {
        use std::sync::Arc;
        use tokio::sync::mpsc;

        use crate::conn::ConnectionProfile;
        use crate::pool::HubPool;

        let engine = Arc::new(NotifyEngine::new());
        let mut connected_hubs = HashSet::new();

        // 1. 单元测试 reconcile_connection_states：清库重连（序号倒退）与断线移除均正确对账。
        apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(500));
        apply_connection_state(&mut connected_hubs, &engine, "h2", &connected(20));
        assert_eq!(
            send(
                &engine,
                "h1",
                501,
                Some("s1"),
                finish("t-before", true, false, None)
            )
            .len(),
            1
        );
        // h1 经历清库重连后序号回退至 3，h2 已不在快照中。
        reconcile_connection_states(&mut connected_hubs, &engine, &[("h1".into(), connected(3))]);
        assert!(connected_hubs.contains("h1"));
        assert!(!connected_hubs.contains("h2"));
        assert_eq!(
            send(
                &engine,
                "h1",
                4,
                Some("s1"),
                finish("t-after-reset", true, false, None)
            )
            .len(),
            1,
            "Lagged 对账后清库重连的后续事件不得被旧游标永久静音"
        );

        // 2. 端到端验证 run_notify_consumer 触发真实广播 Lagged 后自动对账清库重连。
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
        pool.set_test_slot_state("h-reset", connected(100));
        let live_engine = Arc::new(NotifyEngine::new());
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_notify_consumer(
            Arc::clone(&pool),
            Arc::clone(&live_engine),
            move |payload, _| {
                let _ = seen_tx.send(payload);
            },
        ));
        tokio::task::yield_now().await;
        // 先让 consumer 真实记录 h-reset 已在线且 last_seen_seq 推进到 101。
        pool.send_test_state("h-reset", connected(100));
        pool.send_test_envelope("h-reset", 101, Some("s1"), finish("old", true, false, None));
        let before = tokio::time::timeout(std::time::Duration::from_secs(2), seen_rx.recv())
            .await
            .expect("等待初始通知超时")
            .expect("通知通道");
        assert_eq!(before.body, "已完成");

        // 模拟清库重连（latest_seq 回退至 2）被 Lagged 跳过，随后到来 seq=3 的新完工事件。
        pool.set_test_slot_state("h-reset", connected(2));
        pool.broadcast_test_lag("h-reset");
        pool.send_test_envelope(
            "h-reset",
            3,
            Some("s1"),
            finish("after-lag", true, false, None),
        );
        let got = tokio::time::timeout(std::time::Duration::from_secs(2), seen_rx.recv())
            .await
            .expect("等待 Lagged 后通知超时")
            .expect("通知通道");
        assert_eq!(got.body, "已完成");
        task.abort();
        pool.remove_test_slot("h-reset");
    }
}
