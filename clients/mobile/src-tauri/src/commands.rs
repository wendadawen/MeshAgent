//! 移动端暴露给共享前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 严格对齐）。

use std::sync::Arc;

use mesh_connector::{
    ConnectionState, ConnectionVia, FileHubStore, HubEntry, HubNetworkPatch, HubPool,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, LinkInfo, Reply, ServerInfo};
use serde::Serialize;
use tauri::State;

use crate::notify::{MobileNotifier, NotifyPrefs, NotifyTarget};

pub struct MobileState {
    pub pool: Arc<HubPool>,
    pub hubs: Arc<FileHubStore>,
    pub notifier: Arc<MobileNotifier>,
}

type CommandResult<T> = Result<T, ErrorPayload>;

/// 推给前端的连接状态快照。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HubConnectionStateDto {
    Disconnected {
        reason: Option<ErrorPayload>,
    },
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: ServerInfo,
        link: Option<LinkInfo>,
        latest_seq: u64,
        latency_ms: Option<u64>,
        via: ConnectionVia,
    },
    Reconnecting {
        attempt: u32,
    },
}

impl From<ConnectionState> for HubConnectionStateDto {
    fn from(value: ConnectionState) -> Self {
        match value {
            ConnectionState::Disconnected { reason } => Self::Disconnected { reason },
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Connected {
                server,
                link,
                latest_seq,
                latency_ms,
                via,
            } => Self::Connected {
                server,
                link,
                latest_seq,
                latency_ms,
                via,
            },
            ConnectionState::Reconnecting { attempt } => Self::Reconnecting { attempt },
        }
    }
}

/// 移动端不支持在本机启动 Hub，固定返回 `supported = false`。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHubStatusDto {
    pub supported: bool,
    pub running: bool,
    pub pairing_code: Option<String>,
}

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
    let hubs = state.hubs.list()?;
    Ok(hubs.iter().map(HubEntry::from).collect())
}

#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, MobileState>,
    code: String,
    device_name: Option<String>,
) -> CommandResult<HubEntry> {
    let link_name = device_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(default_mobile_name);
    let hub = state.pool.pair(&code, &link_name).await?;
    state.hubs.save(&hub)?;
    Ok(HubEntry::from(&hub))
}

#[tauri::command]
pub async fn mesh_remove_hub(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    let _ = state.pool.disconnect(&hub_id).await;
    state.notifier.clear_hub(&hub_id);
    Ok(state.hubs.remove(&hub_id)?)
}

#[tauri::command]
pub async fn mesh_update_hub_network(
    state: State<'_, MobileState>,
    hub_id: String,
    patch: HubNetworkPatch,
) -> CommandResult<HubEntry> {
    state.hubs.update_network(&hub_id, patch)
}

#[tauri::command]
pub async fn mesh_connect(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    let hub = state
        .hubs
        .list()?
        .into_iter()
        .find(|hub| hub.hub_id == hub_id)
        .ok_or(ErrorCode::HubNotFound)?;
    Ok(state.pool.connect(hub).await?)
}

#[tauri::command]
pub async fn mesh_disconnect(state: State<'_, MobileState>, hub_id: String) -> CommandResult<()> {
    Ok(state.pool.disconnect(&hub_id).await?)
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, MobileState>,
    hub_id: String,
) -> CommandResult<HubConnectionStateDto> {
    Ok(state.pool.state(&hub_id).await.map_or(
        HubConnectionStateDto::Disconnected { reason: None },
        HubConnectionStateDto::from,
    ))
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, MobileState>,
    hub_id: String,
    command: Command,
) -> CommandResult<Reply> {
    let reply = state.pool.send_command(&hub_id, command).await?;
    state.notifier.observe_reply(&hub_id, &reply);
    if let Reply::HubSettings(ref settings) = reply
        && let Err(err) = state.hubs.sync_hub_name(&hub_id, &settings.name)
    {
        tracing::warn!(hub = %hub_id, "同步移动端 Hub 设置名称失败: {err}");
    }
    Ok(reply)
}

#[tauri::command]
pub async fn mesh_local_hub_status() -> CommandResult<LocalHubStatusDto> {
    Ok(LocalHubStatusDto {
        supported: false,
        running: false,
        pairing_code: None,
    })
}

#[tauri::command]
pub async fn mesh_start_local_hub() -> CommandResult<()> {
    Err(ErrorPayload::new(
        ErrorCode::Unsupported,
        "移动端不支持启动本机 Hub",
    ))
}

/// 认领移动端冷启动期间暂存的通知点击定位目标，同时标记前端已就绪。
#[tauri::command]
pub fn mesh_take_pending_notification(state: State<'_, MobileState>) -> Option<NotifyTarget> {
    state.notifier.take_pending_target()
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

#[tauri::command]
pub fn mesh_open_external(url: String) -> CommandResult<()> {
    let clean = url.trim();
    if !(clean.starts_with("https://") || clean.starts_with("http://")) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "仅允许打开 http:// 或 https:// 外部链接",
        ));
    }
    Err(ErrorPayload::new(
        ErrorCode::Unsupported,
        "当前宿主未提供系统浏览器打开能力",
    ))
}
