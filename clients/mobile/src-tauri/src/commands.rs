//! 移动端暴露给共享前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 严格对齐）。
//!
//! 通用 Hub 操作与 HTML 预览经 `clients/tauri_shared.rs` 复用，此处仅保留移动端通知同步与认领。

use std::sync::Arc;

use mesh_connector::HubClient;
use mesh_connector::notify::{NotifyEngine, NotifyPrefs, NotifyTarget};
use mesh_protocol::Reply;
use tauri::{AppHandle, State};

use crate::notify::{self, ActiveSessionTracker};

pub struct MobileState {
    pub app: AppHandle,
    pub client: HubClient,
    pub notifier: Arc<NotifyEngine>,
    pub active_session: Arc<ActiveSessionTracker>,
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
        let ids = state.notifier.dismiss_session(&hub, &sid);
        notify::cancel_ids(&state.app, ids);
    }
}

/// 打开或聚焦指定会话时撤回该会话留在系统通知栏的提醒卡片。
#[tauri::command]
pub fn mesh_dismiss_session_notifications(
    state: State<'_, MobileState>,
    hub_id: String,
    session_id: String,
) {
    let ids = state.notifier.dismiss_session(&hub_id, &session_id);
    notify::cancel_ids(&state.app, ids);
}
