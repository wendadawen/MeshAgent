//! 移动端暴露给共享前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 严格对齐）。
//!
//! 通用 Hub 操作直接委托给 `mesh_connector::HubClient`，此处仅保留移动端通知同步与认领。

use std::sync::Arc;

use mesh_connector::notify::{NotifyEngine, NotifyPrefs, NotifyTarget};
use mesh_connector::{
    HtmlPreviewHandle, HtmlPreviewStore, HubClient, HubConnectionStateDto, HubEntry,
    HubNetworkPatch,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use tauri::State;

use crate::notify::ActiveSessionTracker;

pub struct MobileState {
    pub client: HubClient,
    pub notifier: Arc<NotifyEngine>,
    pub active_session: Arc<ActiveSessionTracker>,
}

type CommandResult<T> = Result<T, ErrorPayload>;

fn default_mobile_name() -> String {
    #[cfg(target_os = "android")]
    {
        "Android 手机".to_owned()
    }
    #[cfg(target_os = "ios")]
    {
        "iPhone".to_owned()
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        "MeshAgent 移动端".to_owned()
    }
}

#[tauri::command]
pub async fn mesh_list_hubs(state: State<'_, MobileState>) -> CommandResult<Vec<HubEntry>> {
    state.client.list_hubs().await
}

#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, MobileState>,
    code: String,
    device_name: Option<String>,
) -> CommandResult<HubEntry> {
    state
        .client
        .pair_hub(&code, device_name.as_deref(), default_mobile_name)
        .await
}

#[tauri::command]
pub async fn mesh_remove_hub(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    state.active_session.clear_hub(&hub_id);
    state.notifier.clear_hub(&hub_id);
    let res = state.client.remove_hub(&hub_id).await;
    // 停机窗口期间连接任务仍可能吐出残留事件并回填通知状态，移除完成后再清一次彻底兜底。
    state.notifier.clear_hub(&hub_id);
    res
}

#[tauri::command]
pub async fn mesh_update_hub_network(
    state: State<'_, MobileState>,
    hub_id: String,
    patch: HubNetworkPatch,
) -> CommandResult<HubEntry> {
    state.client.update_hub_network(&hub_id, patch).await
}

#[tauri::command]
pub async fn mesh_connect(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    state.client.connect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_disconnect(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    state.client.disconnect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, MobileState>,
    hub_id: String,
) -> CommandResult<HubConnectionStateDto> {
    Ok(state.client.hub_state(&hub_id).await)
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, MobileState>,
    hub_id: String,
    command: Command,
) -> CommandResult<Reply> {
    let reply = state.client.send_command(&hub_id, command).await?;
    state.notifier.observe_reply(&hub_id, &reply);
    Ok(reply)
}

/// 认领移动端冷启动期间暂存的通知点击定位目标，同时标记前端已就绪。
#[tauri::command]
pub fn mesh_take_pending_notification(state: State<'_, MobileState>) -> Option<NotifyTarget> {
    state.notifier.take_pending()
}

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

/// 同步移动端前台当前正查看的 `(hub_id, session_id)`，用于静默同会话系统通知弹窗。
#[tauri::command]
pub fn mesh_set_active_session(
    state: State<'_, MobileState>,
    hub_id: Option<String>,
    session_id: Option<String>,
) {
    state
        .active_session
        .set(hub_id.as_deref(), session_id.as_deref());
}

/// 登记本地 HTML 预览文档并返回隔离协议 URL（与主窗口严格 CSP 解耦，允许单文件 HTML 内联脚本）。
#[tauri::command]
pub fn mesh_register_html_preview(
    state: State<'_, Arc<HtmlPreviewStore>>,
    html: String,
) -> CommandResult<HtmlPreviewHandle> {
    state
        .register(html)
        .map_err(|detail| ErrorPayload::new(ErrorCode::InvalidInput, detail))
}

/// 注销不再使用的本地 HTML 预览文档，释放内存。
#[tauri::command]
pub fn mesh_revoke_html_preview(state: State<'_, Arc<HtmlPreviewStore>>, id: String) {
    state.revoke(&id);
}
