//! 客户端聚焦状态与高频流过滤注册表：记录每条连接的当前聚焦会话、前台活跃态、桌面端身份与正文流过滤模式。
//!
//! 职责单一：
//! 1. 判定是否存在另一台处于前台且正在直视同一会话的桌面端，用于抑制移动端重复完成通知；
//! 2. 按连接显式上报的 `StreamFilter` 跳过非关注会话的高频正文/工具流水，节省移动网络与中继带宽。

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use mesh_protocol::{Event, EventEnvelope, StreamFilter};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusState {
    session_id: Option<String>,
    active: bool,
    desktop: bool,
    stream: StreamFilter,
}

#[derive(Default)]
pub(crate) struct FocusRegistry {
    conns: StdMutex<HashMap<Uuid, FocusState>>,
}

fn normalize_stream(stream: StreamFilter) -> StreamFilter {
    match stream {
        StreamFilter::Session { session_id } => {
            let trimmed = session_id.trim();
            if trimmed.is_empty() {
                StreamFilter::None
            } else {
                StreamFilter::Session {
                    session_id: trimmed.to_owned(),
                }
            }
        }
        other => other,
    }
}

impl FocusRegistry {
    /// 更新指定连接的聚焦会话、前后台状态与高频流过滤模式。
    pub(crate) fn set(
        &self,
        conn_id: Uuid,
        session_id: Option<String>,
        active: bool,
        desktop: bool,
        stream: StreamFilter,
    ) {
        let cleaned = session_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        crate::util::lock_unpoisoned(&self.conns).insert(
            conn_id,
            FocusState {
                session_id: cleaned,
                active,
                desktop,
                stream: normalize_stream(stream),
            },
        );
    }

    /// 连接断开时清理其聚焦状态。
    pub(crate) fn remove(&self, conn_id: Uuid) {
        crate::util::lock_unpoisoned(&self.conns).remove(&conn_id);
    }

    /// 是否存在另一台前台活跃的桌面端正在直视同一会话（用于抑制移动端重复完成通知）。
    pub(crate) fn has_other_desktop_viewing(
        &self,
        conn_id: Uuid,
        session_id: Option<&str>,
    ) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let map = crate::util::lock_unpoisoned(&self.conns);
        map.iter().any(|(other_id, state)| {
            *other_id != conn_id
                && state.desktop
                && state.active
                && state.session_id.as_deref() == Some(sid)
        })
    }

    /// 仅在非打断成功回合且存在另一台前台直视同会话的桌面端时置位 `suppress_notify`，实时与补齐路径共用。
    pub(crate) fn apply_suppress_notify(&self, conn_id: Uuid, envelope: &mut EventEnvelope) {
        if let Event::TurnFinished {
            ok: true,
            interrupted: false,
            ref mut suppress_notify,
            ..
        } = envelope.event
            && self.has_other_desktop_viewing(conn_id, envelope.session_id.as_deref())
        {
            *suppress_notify = true;
        }
    }

    /// 按连接声明的 `StreamFilter` 判断是否应跳过该会话的高频正文与工具事件。
    pub(crate) fn should_skip_body_stream(&self, conn_id: Uuid, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let map = crate::util::lock_unpoisoned(&self.conns);
        let Some(state) = map.get(&conn_id) else {
            return false;
        };
        match &state.stream {
            StreamFilter::All => false,
            StreamFilter::None => true,
            StreamFilter::Session { session_id } => session_id != sid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_detects_other_active_desktop_presence_for_notification_suppression() {
        let reg = FocusRegistry::default();
        let desktop = Uuid::new_v4();
        let mobile = Uuid::new_v4();

        reg.set(desktop, Some("s1".into()), true, true, StreamFilter::All);
        reg.set(mobile, Some("s2".into()), true, false, StreamFilter::All);

        assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(desktop, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s2")));
        assert!(!reg.has_other_desktop_viewing(mobile, None));

        reg.set(desktop, Some("s1".into()), false, true, StreamFilter::All);
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

        reg.remove(desktop);
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));
    }

    #[test]
    fn stream_filter_skips_only_unwatched_sessions_and_respects_none_and_all() {
        let reg = FocusRegistry::default();
        let conn = Uuid::new_v4();
        assert!(!reg.should_skip_body_stream(conn, Some("s1")));

        reg.set(
            conn,
            Some("s1".into()),
            true,
            false,
            StreamFilter::Session {
                session_id: " s1 ".into(),
            },
        );
        assert!(!reg.should_skip_body_stream(conn, Some("s1")));
        assert!(reg.should_skip_body_stream(conn, Some("s2")));
        assert!(!reg.should_skip_body_stream(conn, None));

        reg.set(conn, None, false, false, StreamFilter::None);
        assert!(reg.should_skip_body_stream(conn, Some("s1")));
        assert!(reg.should_skip_body_stream(conn, Some("s2")));

        reg.set(
            conn,
            None,
            true,
            false,
            StreamFilter::Session {
                session_id: "   ".into(),
            },
        );
        assert!(reg.should_skip_body_stream(conn, Some("s1")));

        reg.set(conn, None, false, true, StreamFilter::All);
        assert!(!reg.should_skip_body_stream(conn, Some("s1")));
    }

    #[test]
    fn apply_suppress_notify_marks_only_successful_non_interrupted_turns_with_other_desktop() {
        let reg = FocusRegistry::default();
        let desktop = Uuid::new_v4();
        let mobile = Uuid::new_v4();
        reg.set(desktop, Some("s1".into()), true, true, StreamFilter::All);

        let mk = |ok: bool, interrupted: bool| EventEnvelope {
            seq: 1,
            ts: 0,
            session_id: Some("s1".into()),
            event: Event::TurnFinished {
                turn_id: "t1".into(),
                ok,
                interrupted,
                error: None,
                duration_ms: 1,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
            },
        };

        let mut env_ok = mk(true, false);
        reg.apply_suppress_notify(mobile, &mut env_ok);
        assert!(matches!(
            env_ok.event,
            Event::TurnFinished {
                suppress_notify: true,
                ..
            }
        ));

        let mut env_self = mk(true, false);
        reg.apply_suppress_notify(desktop, &mut env_self);
        assert!(matches!(
            env_self.event,
            Event::TurnFinished {
                suppress_notify: false,
                ..
            }
        ));

        let mut env_err = mk(false, false);
        reg.apply_suppress_notify(mobile, &mut env_err);
        let mut env_int = mk(true, true);
        reg.apply_suppress_notify(mobile, &mut env_int);
        assert!(matches!(
            env_err.event,
            Event::TurnFinished {
                suppress_notify: false,
                ..
            }
        ));
        assert!(matches!(
            env_int.event,
            Event::TurnFinished {
                suppress_notify: false,
                ..
            }
        ));
    }
}
