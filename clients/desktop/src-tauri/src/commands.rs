//! 暴露给前端的原生指令（与 `clients/ui/src/bridge/interface.ts` 字段严格对齐）。

use std::sync::Arc;

use mesh_connector::{ConnectionState, HubConfig, HubConnector, HubPool, HubStore};
use mesh_protocol::{Command, Reply, ServerInfo};
use serde::Serialize;
use tauri::State;

use crate::device::device_name;
use crate::hub_store::FileHubStore;
use crate::local_hub::{LocalHub, LocalHubStatus};

pub struct DesktopState {
    pub pool: Arc<HubPool>,
    pub hubs: FileHubStore,
    pub local_hub: LocalHub,
}

/// 前端看到的已保存 Hub（凭证只留在原生层）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubEntryDto {
    pub hub_id: String,
    pub name: String,
    pub lan_urls: Vec<String>,
}

impl From<&HubConfig> for HubEntryDto {
    fn from(hub: &HubConfig) -> Self {
        Self {
            hub_id: hub.hub_id.clone(),
            name: hub.name.clone(),
            lan_urls: hub.lan_urls.clone(),
        }
    }
}

/// 推给前端的连接状态快照。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HubConnectionStateDto {
    Disconnected,
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: ServerInfo,
        latest_seq: u64,
        latency_ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Reconnecting { attempt: u32, last_error: String },
}

impl From<ConnectionState> for HubConnectionStateDto {
    fn from(value: ConnectionState) -> Self {
        match value {
            ConnectionState::Disconnected => Self::Disconnected,
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Connected {
                server,
                latest_seq,
                latency_ms,
            } => Self::Connected {
                server,
                latest_seq,
                latency_ms,
            },
            ConnectionState::Reconnecting {
                attempt,
                last_error,
            } => Self::Reconnecting {
                attempt,
                last_error,
            },
        }
    }
}

#[tauri::command]
pub async fn mesh_list_hubs(state: State<'_, DesktopState>) -> Result<Vec<HubEntryDto>, String> {
    let hubs = state.hubs.list().map_err(|err| err.to_string())?;
    Ok(hubs.iter().map(HubEntryDto::from).collect())
}

/// 用配对码添加 Hub：换取凭证后保存，Link 名称默认取本机设备名。
#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, DesktopState>,
    code: String,
) -> Result<HubEntryDto, String> {
    let hub = state
        .pool
        .pair(&code, &device_name())
        .await
        .map_err(|err| err.to_string())?;
    state.hubs.save(&hub).map_err(|err| err.to_string())?;
    Ok(HubEntryDto::from(&hub))
}

#[tauri::command]
pub async fn mesh_remove_hub(state: State<'_, DesktopState>, hub_id: String) -> Result<(), String> {
    let _ = state.pool.disconnect(&hub_id).await;
    state.hubs.remove(&hub_id).map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn mesh_connect(state: State<'_, DesktopState>, hub_id: String) -> Result<(), String> {
    let hub = state
        .hubs
        .list()
        .map_err(|err| err.to_string())?
        .into_iter()
        .find(|hub| hub.hub_id == hub_id)
        .ok_or("未找到该 Hub")?;
    state.pool.connect(hub).await.map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn mesh_disconnect(state: State<'_, DesktopState>, hub_id: String) -> Result<(), String> {
    state
        .pool
        .disconnect(&hub_id)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, DesktopState>,
    hub_id: String,
) -> Result<HubConnectionStateDto, String> {
    Ok(state
        .pool
        .state(&hub_id)
        .await
        .map_or(HubConnectionStateDto::Disconnected, HubConnectionStateDto::from))
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, DesktopState>,
    hub_id: String,
    command: Command,
) -> Result<Reply, String> {
    state
        .pool
        .send_command(&hub_id, command)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn mesh_local_hub_status(
    state: State<'_, DesktopState>,
) -> Result<LocalHubStatus, String> {
    Ok(state.local_hub.status().await)
}

#[tauri::command]
pub async fn mesh_start_local_hub(state: State<'_, DesktopState>) -> Result<(), String> {
    state.local_hub.start().await
}
