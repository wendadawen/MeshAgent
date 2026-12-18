//! 连接级流控过滤与重连补齐预算：
//! - 限制单次 `since_seq` / 滞后补齐的事件条数与序列化字节数，超限优雅退回轻量快照重同步；
//! - 当 Link 显式设置聚焦会话或订阅集合时，过滤非聚焦顶层会话的高频流式正文增量，
//!   完整保留状态变更、审批、提问、回合起止与协作更新等轻量控制事件。

use std::collections::HashSet;
use std::io;

use mesh_protocol::{Event, EventEnvelope, HubScope, Session};

use crate::gateway::AppState;

/// 单次断线补齐允许逐条回放的最大事件数，超出后退回轻量快照重同步。
pub(in crate::gateway) const CATCHUP_MAX_EVENTS: usize = 256;
/// 单次断线补齐允许逐条回放的最大序列化字节数（1 MiB），防止弱网/中继通道被历史正文淹没。
pub(in crate::gateway) const CATCHUP_MAX_BYTES: usize = 1024 * 1024;
/// 退回快照重同步时最多附带的活跃会话元数据条数。
const FALLBACK_MAX_SESSIONS: usize = 64;

/// 统计单条事件信封 JSON 序列化字节数（零堆分配）。
pub(in crate::gateway) fn estimate_envelope_bytes(envelope: &EventEnvelope) -> usize {
    struct ByteCounter(usize);
    impl io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, envelope);
    counter.0
}

/// 单次补齐过程的条数与体积预算追踪器。
#[derive(Debug, Clone)]
pub(in crate::gateway) struct CatchupBudget {
    sent_events: usize,
    sent_bytes: usize,
    max_events: usize,
    max_bytes: usize,
}

impl Default for CatchupBudget {
    fn default() -> Self {
        Self::new(CATCHUP_MAX_EVENTS, CATCHUP_MAX_BYTES)
    }
}

impl CatchupBudget {
    pub(in crate::gateway) fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            sent_events: 0,
            sent_bytes: 0,
            max_events,
            max_bytes,
        }
    }

    /// 尝试计入一条即将发送的补齐事件；若超条数或体积上限则返回 `false`（触发快照重同步）。
    pub(in crate::gateway) fn try_consume(&mut self, envelope: &EventEnvelope) -> bool {
        let next_events = self.sent_events.saturating_add(1);
        if next_events > self.max_events {
            return false;
        }
        let bytes = estimate_envelope_bytes(envelope);
        let next_bytes = self.sent_bytes.saturating_add(bytes);
        if next_bytes > self.max_bytes {
            return false;
        }
        self.sent_events = next_events;
        self.sent_bytes = next_bytes;
        true
    }
}

/// 纯高频流式正文增量：非聚焦顶层会话可安全跳过，切回会话时通过 `get_session` 拉取最新完整记录。
/// 状态、审批、提问、回合边界、协作进度与控制面失效事件均不在此列，保证零丢失。
pub(in crate::gateway) fn is_stream_delta_event(event: &Event) -> bool {
    matches!(
        event,
        Event::TextDelta { .. } | Event::ThinkingDelta { .. } | Event::StreamRollback { .. }
    )
}

/// 单连接级会话聚焦/订阅过滤器。未设置聚焦或订阅集合时放行全部顶层会话（保持向后兼容）。
#[derive(Debug, Default, Clone)]
pub(in crate::gateway) struct FocusFilter {
    focused: Option<String>,
    subscribed: Option<HashSet<String>>,
}

impl FocusFilter {
    /// 设置单个聚焦会话；传 `None` 取消聚焦并恢复兼容全量顶层推送。
    #[cfg(test)]
    pub(in crate::gateway) fn set_focused(&mut self, session_id: Option<String>) {
        self.focused = session_id;
    }

    /// 设置显式订阅会话集合；传 `None` 清除显式订阅集合。
    #[cfg(test)]
    pub(in crate::gateway) fn set_subscribed(&mut self, session_ids: Option<HashSet<String>>) {
        self.subscribed = session_ids;
    }

    /// 判断当前连接是否应接收该顶层会话的高频流式正文增量。
    pub(in crate::gateway) fn allows_delta(&self, session_id: &str) -> bool {
        if self.focused.is_none() && self.subscribed.is_none() {
            return true;
        }
        if self.focused.as_deref() == Some(session_id) {
            return true;
        }
        self.subscribed
            .as_ref()
            .is_some_and(|set| set.contains(session_id))
    }

    /// 是否存在显式聚焦或订阅限制。
    pub(in crate::gateway) fn is_active(&self) -> bool {
        self.focused.is_some() || self.subscribed.is_some()
    }
}

/// 构造补齐超限或游标失配后的轻量快照重同步事件序列。
/// 前置 `SessionUpdated` 与控制域失效事件使用 `seq = 0`（不污染严格递增历史游标），
/// 末条 `HubInvalidated` 携带目标 `target_seq` 以把连接与前端水位安全推进到最新。
pub(in crate::gateway) async fn build_resync_events(
    state: &AppState,
    target_seq: u64,
) -> Vec<EventEnvelope> {
    let sessions: Vec<Session> = state
        .sessions
        .list_sessions(false, None)
        .await
        .unwrap_or_default();
    let ts = chrono::Utc::now().timestamp_millis();
    let mut out = Vec::with_capacity(sessions.len().min(FALLBACK_MAX_SESSIONS) + 4);
    for session in sessions.into_iter().take(FALLBACK_MAX_SESSIONS) {
        let sid = session.id.clone();
        out.push(EventEnvelope {
            seq: 0,
            ts,
            session_id: Some(sid),
            event: Event::SessionUpdated {
                session: Box::new(session),
            },
        });
    }
    for scope in [HubScope::Links, HubScope::Providers, HubScope::Mcps] {
        out.push(EventEnvelope {
            seq: 0,
            ts,
            session_id: None,
            event: Event::HubInvalidated { scope },
        });
    }
    // 末条携带 target_seq，通知连接端与 UI 同步推进权威水位并刷新 Settings 控制域。
    out.push(EventEnvelope {
        seq: target_seq,
        ts,
        session_id: None,
        event: Event::HubInvalidated {
            scope: HubScope::Settings,
        },
    });
    out
}

#[cfg(test)]
#[path = "stream_filter_tests.rs"]
mod tests;
