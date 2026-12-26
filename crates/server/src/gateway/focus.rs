//! 客户端聚焦状态与高频流过滤注册表：记录每条连接的当前聚焦会话、前台活跃态、桌面端身份与正文流过滤模式。
//!
//! 职责单一：
//! 1. 判定是否存在另一台处于前台且正在直视同一会话的桌面端，用于抑制移动端重复完成通知；
//! 2. 按连接显式上报的 `StreamFilter` 跳过非关注会话的高频正文/工具流水，节省移动网络与中继带宽。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{Event, EventEnvelope, StreamFilter};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

/// 同一 Link 共享的常规在途请求上限（防止多连接倍增并发）。
pub(super) const LINK_MAX_INFLIGHT_RPCS: usize = 64;
/// 同一 Link 共享的紧急控制指令在途上限。
pub(super) const LINK_MAX_EMERGENCY_INFLIGHT_RPCS: usize = 16;
/// 同一 Link 允许同时存活（含待踢下线旧连接）的最大连接数上限。
pub(super) const MAX_CONNS_PER_LINK: usize = 4;

struct LinkQuota {
    inflight: Arc<Semaphore>,
    emergency_inflight: Arc<Semaphore>,
    active_conns: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusState {
    link_id: Option<String>,
    session_id: Option<String>,
    active: bool,
    desktop: bool,
    stream: StreamFilter,
}

struct ConnMeta {
    link_id: String,
    superseded: bool,
    kick_tx: watch::Sender<bool>,
}

/// 新认证连接注册成功后的共享配额与被取代通知句柄。
pub(super) struct RegisteredConn {
    pub(super) superseded_rx: watch::Receiver<bool>,
    pub(super) inflight: Arc<Semaphore>,
    pub(super) emergency_inflight: Arc<Semaphore>,
}

#[derive(Default)]
struct FocusInner {
    conns: HashMap<Uuid, FocusState>,
    conn_meta: HashMap<Uuid, ConnMeta>,
    link_latest: HashMap<String, Uuid>,
    link_quotas: HashMap<String, LinkQuota>,
}

impl FocusInner {
    /// 将 `conn_id` 激活为该 Link 当前唯一有效连接，立即驱逐并向旧连接广播踢下线信号。
    fn activate_conn(&mut self, conn_id: Uuid, link_id: &str) -> Option<watch::Receiver<bool>> {
        if let Some(prev_id) = self.link_latest.insert(link_id.to_owned(), conn_id)
            && prev_id != conn_id
        {
            self.conns.remove(&prev_id);
            if let Some(prev_meta) = self.conn_meta.get_mut(&prev_id) {
                prev_meta.superseded = true;
                let _ = prev_meta.kick_tx.send(true);
            }
        }
        self.conns
            .retain(|id, state| *id == conn_id || state.link_id.as_deref() != Some(link_id));
        if let Some(meta) = self.conn_meta.get_mut(&conn_id) {
            meta.superseded = false;
            return None;
        }
        let (kick_tx, kick_rx) = watch::channel(false);
        self.conn_meta.insert(
            conn_id,
            ConnMeta {
                link_id: link_id.to_owned(),
                superseded: false,
                kick_tx,
            },
        );
        Some(kick_rx)
    }
}

#[derive(Default)]
pub(crate) struct FocusRegistry {
    inner: StdMutex<FocusInner>,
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
    /// 新认证连接上线时登记其所属 Link：校验单 Link 最大连接数、分配共享并发信号量，并踢下线同 Link 旧连接。
    pub(super) fn register_conn(&self, conn_id: Uuid, link_id: &str) -> Option<RegisteredConn> {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        let quota = inner
            .link_quotas
            .entry(link_id.to_owned())
            .or_insert_with(|| LinkQuota {
                inflight: Arc::new(Semaphore::new(LINK_MAX_INFLIGHT_RPCS)),
                emergency_inflight: Arc::new(Semaphore::new(LINK_MAX_EMERGENCY_INFLIGHT_RPCS)),
                active_conns: 0,
            });
        if quota.active_conns >= MAX_CONNS_PER_LINK {
            return None;
        }
        quota.active_conns += 1;
        let inflight = Arc::clone(&quota.inflight);
        let emergency_inflight = Arc::clone(&quota.emergency_inflight);
        let superseded_rx = inner
            .activate_conn(conn_id, link_id)
            .unwrap_or_else(|| watch::channel(false).1);
        Some(RegisteredConn {
            superseded_rx,
            inflight,
            emergency_inflight,
        })
    }

    /// 按所属 Link 更新指定连接的聚焦会话、前后台状态与高频流过滤模式；
    /// 返回 `false` 表示该连接已被新连接取代并被拒绝更新。
    pub(crate) fn set_for_link(
        &self,
        conn_id: Uuid,
        link_id: &str,
        session_id: Option<String>,
        active: bool,
        desktop: bool,
        stream: StreamFilter,
    ) -> bool {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        match inner.conn_meta.get(&conn_id) {
            Some(meta) if meta.superseded => return false,
            Some(meta) if meta.link_id == link_id => {
                if inner
                    .link_latest
                    .get(link_id)
                    .is_some_and(|latest| *latest != conn_id)
                {
                    return false;
                }
            }
            _ => {
                let _ = inner.activate_conn(conn_id, link_id);
            }
        }
        let cleaned = session_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());
        inner.conns.insert(
            conn_id,
            FocusState {
                link_id: Some(link_id.to_owned()),
                session_id: cleaned,
                active,
                desktop,
                stream: normalize_stream(stream),
            },
        );
        true
    }

    /// 更新指定连接的聚焦会话、前后台状态与高频流过滤模式（单测无 Link 身份辅助入口）。
    #[cfg(test)]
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
        crate::util::lock_unpoisoned(&self.inner).conns.insert(
            conn_id,
            FocusState {
                link_id: None,
                session_id: cleaned,
                active,
                desktop,
                stream: normalize_stream(stream),
            },
        );
    }

    /// 连接断开时清理其聚焦状态、连接元数据与共享配额引用计数，且不误删已被新连接接管的 `link_latest`。
    pub(crate) fn remove(&self, conn_id: Uuid) {
        let mut inner = crate::util::lock_unpoisoned(&self.inner);
        inner.conns.remove(&conn_id);
        if let Some(meta) = inner.conn_meta.remove(&conn_id) {
            if inner
                .link_latest
                .get(&meta.link_id)
                .is_some_and(|latest| *latest == conn_id)
            {
                inner.link_latest.remove(&meta.link_id);
            }
            if let Some(quota) = inner.link_quotas.get_mut(&meta.link_id) {
                quota.active_conns = quota.active_conns.saturating_sub(1);
                if quota.active_conns == 0 {
                    inner.link_quotas.remove(&meta.link_id);
                }
            }
        }
    }

    /// 是否存在另一台前台活跃的桌面端正在直视同一会话（用于抑制移动端重复完成通知，同一 Link 的过期连接不计入）。
    pub(crate) fn has_other_desktop_viewing(
        &self,
        conn_id: Uuid,
        session_id: Option<&str>,
    ) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let inner = crate::util::lock_unpoisoned(&self.inner);
        let self_link_id = inner
            .conn_meta
            .get(&conn_id)
            .map(|meta| meta.link_id.as_str())
            .or_else(|| {
                inner
                    .conns
                    .get(&conn_id)
                    .and_then(|state| state.link_id.as_deref())
            });
        inner.conns.iter().any(|(other_id, state)| {
            *other_id != conn_id
                && self_link_id.is_none_or(|lid| state.link_id.as_deref() != Some(lid))
                && state.desktop
                && state.active
                && state.session_id.as_deref() == Some(sid)
        })
    }

    /// 仅在非打断成功回合、接收端非桌面端且存在另一台前台直视同会话的桌面端时置位 `suppress_notify`。
    pub(crate) fn apply_suppress_notify(&self, conn_id: Uuid, envelope: &mut EventEnvelope) {
        let receiver_is_desktop = crate::util::lock_unpoisoned(&self.inner)
            .conns
            .get(&conn_id)
            .is_some_and(|state| state.desktop);
        if receiver_is_desktop {
            return;
        }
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
        let inner = crate::util::lock_unpoisoned(&self.inner);
        let Some(state) = inner.conns.get(&conn_id) else {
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

        // 另一台桌面端也不得被置位 suppress_notify（V50-846）。
        let desktop2 = Uuid::new_v4();
        reg.set(desktop2, Some("s1".into()), true, true, StreamFilter::All);
        let mut env_desktop = mk(true, false);
        reg.apply_suppress_notify(desktop2, &mut env_desktop);
        assert!(matches!(
            env_desktop.event,
            Event::TurnFinished {
                suppress_notify: false,
                ..
            }
        ));
    }

    #[test]
    fn register_conn_kicks_old_conn_shares_quota_and_caps_conns_per_link() {
        let reg = FocusRegistry::default();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let r1 = reg.register_conn(c1, "link-a").expect("c1 registered");
        assert!(reg.set_for_link(
            c1,
            "link-a",
            Some("s1".into()),
            true,
            true,
            StreamFilter::All
        ));
        let r2 = reg.register_conn(c2, "link-a").expect("c2 registered");
        assert!(*r1.superseded_rx.borrow(), "旧连接必须收到被取代断开信号");
        assert!(
            !reg.set_for_link(
                c1,
                "link-a",
                Some("s1".into()),
                true,
                true,
                StreamFilter::All
            ),
            "被取代连接重发 SetFocus 必须返回 false"
        );
        assert!(Arc::ptr_eq(&r1.inflight, &r2.inflight));
        assert!(Arc::ptr_eq(&r1.emergency_inflight, &r2.emergency_inflight));
        let mut extra = vec![c1, c2];
        while extra.len() < MAX_CONNS_PER_LINK {
            let cid = Uuid::new_v4();
            assert!(reg.register_conn(cid, "link-a").is_some());
            extra.push(cid);
        }
        assert!(reg.register_conn(Uuid::new_v4(), "link-a").is_none());
        for cid in extra {
            reg.remove(cid);
        }
        assert!(reg.register_conn(Uuid::new_v4(), "link-a").is_some());
    }
}
