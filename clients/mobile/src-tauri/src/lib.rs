//! MeshAgent 移动原生壳（Android / iOS）：极薄包装层，100% 复用 `mesh-connector` 与共享界面。

pub mod commands;

use std::sync::Arc;

use mesh_connector::{FileHubStore, HubConnector, HubEvent, HubPool};
use mesh_protocol::EventEnvelope;
use mesh_transport::MeshTransport;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{HubConnectionStateDto, MobileState};

const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BridgeEventDto {
    #[serde(rename_all = "camelCase")]
    StateChanged {
        hub_id: String,
        connection: HubConnectionStateDto,
    },
    #[serde(rename_all = "camelCase")]
    Envelope {
        hub_id: String,
        envelope: EventEnvelope,
    },
}

fn spawn_event_forwarder(app: AppHandle, pool: Arc<HubPool>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "移动端桥接事件流滞后，跳过旧帧继续转发");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let payload = match event {
                HubEvent::StateChanged { hub_id, state } => BridgeEventDto::StateChanged {
                    hub_id,
                    connection: HubConnectionStateDto::from(state),
                },
                HubEvent::Envelope { hub_id, envelope } => {
                    BridgeEventDto::Envelope { hub_id, envelope }
                }
            };
            let _ = app.emit(BRIDGE_EVENT_NAME, payload);
        }
    });
}

/// 启动 MeshAgent 移动端应用（Android / iOS 统一入口）。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let pool = Arc::new(HubPool::new(Arc::new(MeshTransport::client())));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let hubs_file = app.path().app_data_dir()?.join("hubs.json");
            app.manage(MobileState {
                pool: Arc::clone(&pool),
                hubs: FileHubStore::new(hubs_file),
            });
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::mesh_list_hubs,
            commands::mesh_pair_hub,
            commands::mesh_remove_hub,
            commands::mesh_update_hub_network,
            commands::mesh_connect,
            commands::mesh_disconnect,
            commands::mesh_hub_state,
            commands::mesh_send_command,
            commands::mesh_local_hub_status,
            commands::mesh_start_local_hub,
            commands::mesh_notify,
            commands::mesh_open_external,
            commands::mesh_update_state,
            commands::mesh_update_check,
            commands::mesh_update_install,
            commands::mesh_update_config,
            commands::mesh_set_update_config,
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => app.run(|_, _| {}),
        Err(err) => tracing::error!("MeshAgent 移动端启动失败: {err}"),
    }
}
