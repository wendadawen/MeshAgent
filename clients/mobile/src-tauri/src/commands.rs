//! 移动端暴露给共享前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 严格对齐）。

use std::sync::Arc;

use mesh_connector::{
    ConnectionState, ConnectionVia, FileHubStore, HubConfig, HubConnector, HubPool, HubStore,
    sync_hub_name,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, ServerInfo};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_notification::NotificationExt;

use crate::notify::{MobileNotifier, NotifyPrefs};

pub struct MobileState {
    pub pool: Arc<HubPool>,
    pub hubs: Arc<FileHubStore>,
    pub notifier: Arc<MobileNotifier>,
}

type CommandResult<T> = Result<T, ErrorPayload>;

/// 前端看到的已保存 Hub（凭证只留在原生层）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubEntryDto {
    pub hub_id: String,
    pub name: String,
    pub lan_urls: Vec<String>,
    pub relay_url: Option<String>,
    pub lan_first: bool,
    pub use_relay: bool,
}

impl From<&HubConfig> for HubEntryDto {
    fn from(hub: &HubConfig) -> Self {
        Self {
            hub_id: hub.hub_id.clone(),
            name: hub.name.clone(),
            lan_urls: hub.lan_urls.clone(),
            relay_url: hub.relay_url.clone(),
            lan_first: hub.lan_first,
            use_relay: hub.use_relay,
        }
    }
}

/// 修改单个 Hub 的本机网络偏好（未传字段保持不变）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubNetworkPatchDto {
    pub lan_first: Option<bool>,
    pub use_relay: Option<bool>,
    pub relay_url: Option<String>,
}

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
                latest_seq,
                latency_ms,
                via,
            } => Self::Connected {
                server,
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

/// 移动端更新状态兜底快照（移动端通过应用商店或 APK 更新）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateStateDto {
    Idle { current: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConfigDto {
    pub mode: String,
    pub custom_url: String,
    pub auto_check: bool,
    pub builtin_mirrors: Vec<String>,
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
pub async fn mesh_list_hubs(state: State<'_, MobileState>) -> CommandResult<Vec<HubEntryDto>> {
    let hubs = state.hubs.list()?;
    Ok(hubs.iter().map(HubEntryDto::from).collect())
}

#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, MobileState>,
    code: String,
) -> CommandResult<HubEntryDto> {
    let hub = state.pool.pair(&code, &default_mobile_name()).await?;
    state.hubs.save(&hub)?;
    Ok(HubEntryDto::from(&hub))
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
    patch: HubNetworkPatchDto,
) -> CommandResult<HubEntryDto> {
    let hub = state
        .hubs
        .mutate_hub(
            &hub_id,
            Box::new(move |hub: &mut HubConfig| {
                if let Some(lan_first) = patch.lan_first {
                    hub.lan_first = lan_first;
                }
                if let Some(use_relay) = patch.use_relay {
                    hub.use_relay = use_relay;
                }
                if let Some(ref relay_url) = patch.relay_url {
                    let trimmed = relay_url.trim();
                    hub.relay_url = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
                true
            }),
        )?
        .ok_or(ErrorCode::HubNotFound)?;
    Ok(HubEntryDto::from(&hub))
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
        && let Err(err) = sync_hub_name(state.hubs.as_ref(), &hub_id, &settings.name)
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

#[tauri::command]
pub fn mesh_notify(app: AppHandle, title: String, body: String) {
    if let Err(err) = app.notification().builder().title(title).body(body).show() {
        tracing::warn!("移动端系统通知发送失败: {err}");
    }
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

#[tauri::command]
pub async fn mesh_update_state() -> CommandResult<UpdateStateDto> {
    Ok(UpdateStateDto::Idle {
        current: env!("CARGO_PKG_VERSION").to_owned(),
    })
}

#[tauri::command]
pub async fn mesh_update_check() -> CommandResult<UpdateStateDto> {
    mesh_update_state().await
}

#[tauri::command]
pub async fn mesh_update_install() -> CommandResult<()> {
    Err(ErrorPayload::new(
        ErrorCode::Unsupported,
        "移动端暂不支持应用内安装更新",
    ))
}

#[tauri::command]
pub async fn mesh_update_config() -> CommandResult<UpdateConfigDto> {
    Ok(UpdateConfigDto {
        mode: "auto".to_owned(),
        custom_url: String::new(),
        auto_check: false,
        builtin_mirrors: Vec::new(),
    })
}

#[tauri::command]
pub async fn mesh_set_update_config() -> CommandResult<UpdateConfigDto> {
    mesh_update_config().await
}
