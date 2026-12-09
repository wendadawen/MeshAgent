//! MeshAgent 移动原生壳（Android / iOS）：极薄包装层，100% 复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod notify;
pub mod updater;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mesh_connector::{
    ConnectionProfile, ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool,
    sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tracing_subscriber::EnvFilter;

use crate::commands::{HubConnectionStateDto, MobileState};
use crate::notify::MobileNotifier;
use crate::updater::{UpdaterState, spawn_startup_cleanup};

pub(crate) const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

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
        let mut synced_names: HashMap<String, String> = HashMap::new();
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
                        && synced_names.get(&hub_id).map(String::as_str)
                            != Some(server.name.as_str())
                    {
                        match sync_hub_name(hubs.as_ref(), &hub_id, &server.name) {
                            Ok(_) => {
                                synced_names.insert(hub_id.clone(), server.name.clone());
                            }
                            Err(err) => {
                                tracing::warn!(hub = %hub_id, "同步移动端 Hub 名称失败: {err}");
                            }
                        }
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

/// 独立的原生通知消费者：与 WebView 桥接解耦，仅在真正从断开/重连切到已连接时触发 `on_connected`，避免心跳刷新清空补齐窗口。
fn spawn_notifier_listener(app: AppHandle, pool: Arc<HubPool>, notifier: Arc<MobileNotifier>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut connected_hubs: HashSet<String> = HashSet::new();
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "移动端原生通知事件流滞后，结算已暂存补齐通知并继续监听"
                    );
                    notifier.flush_all_catchups(&app);
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                HubEvent::StateChanged {
                    hub_id,
                    state: ConnectionState::Connected { latest_seq, .. },
                } => {
                    if connected_hubs.insert(hub_id.clone()) {
                        notifier.on_connected(&hub_id, latest_seq);
                    }
                }
                HubEvent::StateChanged {
                    hub_id,
                    state:
                        ConnectionState::Disconnected { .. } | ConnectionState::Reconnecting { .. },
                } => {
                    connected_hubs.remove(&hub_id);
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
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));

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
            app.manage(UpdaterState::default());
            spawn_startup_cleanup(app.handle().clone());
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
            commands::mesh_sync_notify_prefs,
            commands::mesh_open_external,
            updater::mesh_update_state,
            updater::mesh_update_check,
            updater::mesh_update_install,
            updater::mesh_update_config,
            updater::mesh_set_update_config,
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => app.run(|_, _| {}),
        Err(err) => tracing::error!("MeshAgent 移动端启动失败: {err}"),
    }
}
