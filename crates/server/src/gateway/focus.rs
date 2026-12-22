//! 客户端聚焦状态注册表：记录每条连接的当前聚焦会话、前台活跃态与桌面端身份。
//!
//! 职责单一：判定是否存在另一台处于前台且正在直视同一会话的桌面端，用于抑制移动端重复完成通知。
//! 绝不基于聚焦态静默丢弃 `TextDelta`/`ThinkingDelta`/`StreamRollback`，防止客户端切窗或切会话后丢失正文回复。

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusState {
    session_id: Option<String>,
    active: bool,
    desktop: bool,
}

#[derive(Default)]
pub(crate) struct FocusRegistry {
    conns: StdMutex<HashMap<Uuid, FocusState>>,
}

impl FocusRegistry {
    /// 更新指定连接的聚焦会话与前后台状态。
    pub(crate) fn set(
        &self,
        conn_id: Uuid,
        session_id: Option<String>,
        active: bool,
        desktop: bool,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_detects_other_active_desktop_presence_for_notification_suppression() {
        let reg = FocusRegistry::default();
        let desktop = Uuid::new_v4();
        let mobile = Uuid::new_v4();

        reg.set(desktop, Some("s1".into()), true, true);
        reg.set(mobile, Some("s2".into()), true, false);

        // 桌面端正在看 s1：手机端应感知到其他桌面端在看 s1，桌面端自身不抑制自己。
        assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(desktop, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s2")));
        assert!(!reg.has_other_desktop_viewing(mobile, None));

        // 桌面端切后台后不再抑制手机端。
        reg.set(desktop, Some("s1".into()), false, true);
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

        reg.remove(desktop);
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));
    }
}
