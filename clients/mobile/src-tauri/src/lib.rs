//! MeshAgent 移动原生壳（Android / iOS）：极薄包装层，100% 复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod notify;

use std::sync::Arc;

use mesh_connector::{
    ConnectionProfile, ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool,
    sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use mesh_transport::MeshTransport;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{HubConnectionStateDto, MobileState};
use crate::notify::MobileNotifier;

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
    StreamLagged,
}

fn spawn_event_forwarder(app: AppHandle, pool: Arc<HubPool>, hubs: Arc<FileHubStore>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "移动端桥接事件流滞后，通知前端重载活跃会话");
                    let _ = app.emit(BRIDGE_EVENT_NAME, BridgeEventDto::StreamLagged);
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let payload = match event {
                HubEvent::StateChanged { hub_id, state } => {
                    if let ConnectionState::Connected { ref server, .. } = state
                        && let Err(err) = sync_hub_name(hubs.as_ref(), &hub_id, &server.name)
                    {
                        tracing::warn!(hub = %hub_id, "同步移动端 Hub 名称失败: {err}");
                    }
                    BridgeEventDto::StateChanged {
                        hub_id,
                        connection: HubConnectionStateDto::from(state),
                    }
                }
                HubEvent::Envelope { hub_id, envelope } => {
                    BridgeEventDto::Envelope { hub_id, envelope }
                }
            };
            let _ = app.emit(BRIDGE_EVENT_NAME, payload);
        }
    });
}

/// 独立的原生通知消费者：与 WebView 桥接解耦，避免后台 WebView 阻塞导致通知丢帧或滞后。
fn spawn_notifier_listener(app: AppHandle, pool: Arc<HubPool>, notifier: Arc<MobileNotifier>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "移动端原生通知事件流滞后，跳过旧帧继续监听");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                HubEvent::StateChanged {
                    hub_id,
                    state: ConnectionState::Connected { latest_seq, .. },
                } => {
                    notifier.on_connected(&hub_id, latest_seq);
                }
                HubEvent::Envelope { hub_id, envelope } => {
                    notifier.handle_envelope(&app, &hub_id, &envelope);
                }
                HubEvent::StateChanged { .. } => {}
            }
        }
    });
}

/// 启动 MeshAgent 移动端应用（Android / iOS 统一入口）。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let pool = Arc::new(HubPool::with_profile(
        Arc::new(MeshTransport::client()),
        ConnectionProfile::Mobile,
    ));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let hubs = Arc::new(FileHubStore::new(
                app.path().app_data_dir()?.join("hubs.json"),
            ));
            let notifier = Arc::new(MobileNotifier::new());
            app.manage(MobileState {
                pool: Arc::clone(&pool),
                hubs: Arc::clone(&hubs),
                notifier: Arc::clone(&notifier),
            });
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool), hubs);
            spawn_notifier_listener(app.handle().clone(), Arc::clone(&pool), notifier);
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
            commands::mesh_sync_notify_prefs,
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
