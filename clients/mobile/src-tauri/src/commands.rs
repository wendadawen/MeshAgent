//! 移动端暴露给共享前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 严格对齐）。
//!
//! 通用 Hub 操作与 HTML 预览经 `clients/tauri_shared.rs` 复用，此处仅保留移动端通知同步与认领。

use std::sync::{Arc, Mutex};

use mesh_connector::HubClient;
use mesh_connector::notify::{NotifyEngine, NotifyPrefs, NotifyTarget};
use mesh_protocol::Reply;
use tauri::{AppHandle, State};

use crate::notify::{self, ActiveSessionTracker};

/// 收到 `ActivityRequested` 后的挂载决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityRequestAction {
    MountNow,
    WaitForDestroy { close_existing: bool },
}

/// 追踪主窗口当前挂载与待重建的 Android Activity ID，避免新旧 Activity 生命周期重叠导致白/黑屏。
#[derive(Debug, Default)]
pub struct ActivityMountState {
    active_activity_id: Option<i32>,
    pending_activity_id: Option<i32>,
}

impl ActivityMountState {
    pub fn on_activity_requested(
        &mut self,
        has_main_window: bool,
        activity_id: i32,
    ) -> ActivityRequestAction {
        if has_main_window {
            if self.active_activity_id == Some(activity_id) {
                return ActivityRequestAction::WaitForDestroy {
                    close_existing: false,
                };
            }
            self.pending_activity_id = Some(activity_id);
            ActivityRequestAction::WaitForDestroy {
                close_existing: true,
            }
        } else {
            self.pending_activity_id = None;
            self.active_activity_id = Some(activity_id);
            ActivityRequestAction::MountNow
        }
    }

    pub fn on_main_window_destroyed(&mut self) -> Option<i32> {
        self.active_activity_id = None;
        self.pending_activity_id
    }

    pub fn take_pending_for_mount(&mut self, has_main_window: bool) -> Option<i32> {
        if has_main_window {
            return None;
        }
        let next = self.pending_activity_id.take()?;
        self.active_activity_id = Some(next);
        Some(next)
    }

    pub fn clear_active_if(&mut self, activity_id: i32) {
        if self.active_activity_id == Some(activity_id) {
            self.active_activity_id = None;
        }
    }

    pub fn clear_pending_if(&mut self, activity_id: i32) {
        if self.pending_activity_id == Some(activity_id) {
            self.pending_activity_id = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_mount_state_handles_overlap_rollback_and_normal_recreate() {
        let mut st = ActivityMountState::default();
        assert_eq!(
            st.on_activity_requested(false, 10),
            ActivityRequestAction::MountNow
        );
        assert_eq!(
            st.on_activity_requested(true, 10),
            ActivityRequestAction::WaitForDestroy {
                close_existing: false
            }
        );
        assert_eq!(
            st.on_activity_requested(true, 20),
            ActivityRequestAction::WaitForDestroy {
                close_existing: true
            }
        );
        assert_eq!(
            st.on_activity_requested(true, 30),
            ActivityRequestAction::WaitForDestroy {
                close_existing: true
            }
        );
        // close_existing 失败回滚只清匹配 ID，不误伤更新的 ID，且同 ID 清空后不死锁。
        st.clear_pending_if(20);
        assert_eq!(st.on_main_window_destroyed(), Some(30));
        st.clear_pending_if(30);
        assert_eq!(st.take_pending_for_mount(false), None);
        assert_eq!(
            st.on_activity_requested(true, 31),
            ActivityRequestAction::WaitForDestroy {
                close_existing: true
            }
        );
        assert_eq!(st.on_main_window_destroyed(), Some(31));
        assert_eq!(st.take_pending_for_mount(true), None);
        assert_eq!(st.take_pending_for_mount(false), Some(31));
        st.clear_active_if(31);
        assert_eq!(
            st.on_activity_requested(false, 31),
            ActivityRequestAction::MountNow
        );
        assert_eq!(st.on_main_window_destroyed(), None);
        assert_eq!(
            st.on_activity_requested(false, 40),
            ActivityRequestAction::MountNow
        );
    }
}

pub struct MobileState {
    pub app: AppHandle,
    pub client: HubClient,
    pub notifier: Arc<NotifyEngine>,
    pub active_session: Arc<ActiveSessionTracker>,
    pub activity_mount: Mutex<ActivityMountState>,
}

fn default_mobile_name() -> String {
    #[cfg(target_os = "android")]
    {
        "Android 手机".to_owned()
    }
    #[cfg(not(target_os = "android"))]
    {
        "MeshAgent 移动端".to_owned()
    }
}

impl crate::tauri_shared::HubShellState for MobileState {
    fn client(&self) -> &HubClient {
        &self.client
    }
    fn default_device_name() -> String {
        default_mobile_name()
    }
    fn before_remove_hub(&self, hub_id: &str) {
        self.active_session.clear_hub(hub_id);
        let ids = self.notifier.clear_hub(hub_id);
        notify::cancel_ids(&self.app, ids);
    }
    fn after_remove_hub(&self, hub_id: &str) {
        // 停机窗口期间连接任务仍可能吐出残留事件并回填通知状态，移除完成后再清一次彻底兜底。
        let ids = self.notifier.clear_hub(hub_id);
        notify::cancel_ids(&self.app, ids);
    }
    fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        self.notifier.observe_reply(hub_id, reply);
    }
    fn dismiss_session_notifications(&self, hub_id: &str, session_id: &str) {
        let (ids, refreshed) = self.notifier.dismiss_session(hub_id, session_id);
        notify::cancel_ids(&self.app, ids);
        notify::refresh_summaries(&self.app, refreshed);
    }
    fn take_pending_notification(&self) -> Option<NotifyTarget> {
        self.notifier.take_pending()
    }
}

crate::tauri_shared::define_shared_hub_commands!(MobileState);

/// 同步前端通知开关到移动端原生通知器。
#[tauri::command]
pub fn mesh_sync_notify_prefs(
    state: State<'_, MobileState>,
    done: bool,
    failed: bool,
    approval: bool,
) {
    state.notifier.set_prefs(NotifyPrefs {
        done,
        failed,
        approval,
    });
}

/// 同步移动端前台当前正查看的 `(hub_id, session_id)`，用于静默同会话弹窗并自动撤回该会话历史系统通知。
#[tauri::command]
pub fn mesh_set_active_session(
    state: State<'_, MobileState>,
    hub_id: Option<String>,
    session_id: Option<String>,
) {
    state
        .active_session
        .set(hub_id.as_deref(), session_id.as_deref());
    if state.active_session.is_foreground()
        && let Some((hub, sid)) = state.active_session.current()
    {
        let (ids, refreshed) = state.notifier.dismiss_session(&hub, &sid);
        notify::cancel_ids(&state.app, ids);
        notify::refresh_summaries(&state.app, refreshed);
    }
}
