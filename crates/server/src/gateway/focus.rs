//! 客户端聚焦状态注册表：记录每条连接的当前聚焦会话、前台活跃态与桌面端身份。
//!
//! 职责单一：
//! 1. 按连接过滤非聚焦会话的高频流式正文增量（`TextDelta` / `ThinkingDelta` / `StreamRollback`），节省移动端流量与渲染开销；
//! 2. 判定是否存在另一台处于前台且正在直视同一会话的桌面端，用于抑制移动端重复完成通知。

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

    /// 是否应跳过向 `conn_id` 推送该会话的流式正文/思考增量。
    /// 未上报过聚焦状态的连接默认全量接收，确保无头脚本与旧测试不受影响。
    pub(crate) fn should_skip_delta(&self, conn_id: Uuid, session_id: Option<&str>) -> bool {
        let Some(sid) = session_id else {
            return false;
        };
        let map = crate::util::lock_unpoisoned(&self.conns);
        let Some(state) = map.get(&conn_id) else {
            return false;
        };
        !state.active || state.session_id.as_deref() != Some(sid)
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
    fn focus_filters_non_focused_deltas_and_detects_desktop_presence() {
        let reg = FocusRegistry::default();
        let desktop = Uuid::new_v4();
        let mobile = Uuid::new_v4();
        let unregistered = Uuid::new_v4();

        // 未注册聚焦状态的连接不跳过增量。
        assert!(!reg.should_skip_delta(unregistered, Some("s1")));

        reg.set(desktop, Some("s1".into()), true, true);
        reg.set(mobile, Some("s2".into()), true, false);

        assert!(!reg.should_skip_delta(desktop, Some("s1")));
        assert!(reg.should_skip_delta(desktop, Some("s2")));
        assert!(reg.should_skip_delta(mobile, Some("s1")));
        assert!(!reg.should_skip_delta(mobile, Some("s2")));
        assert!(!reg.should_skip_delta(mobile, None));

        // 桌面端正在看 s1：手机端应感知到其他桌面端在看 s1，桌面端自身不抑制自己。
        assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(desktop, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s2")));

        // 桌面端切后台后不再抑制手机端。
        reg.set(desktop, Some("s1".into()), false, true);
        assert!(reg.should_skip_delta(desktop, Some("s1")));
        assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

        reg.remove(desktop);
        assert!(!reg.should_skip_delta(desktop, Some("s1")));
    }
}
