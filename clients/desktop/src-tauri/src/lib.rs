//! MeshAgent 桌面原生壳（Mac / Windows）：极薄包装层，直接复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod device;
pub mod local_hub;
pub mod updater;

use std::sync::Arc;

use mesh_connector::{
    ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool, sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use mesh_transport::MeshTransport;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{DesktopState, HubConnectionStateDto};
use crate::local_hub::LocalHub;
use crate::updater::UpdaterState;

pub(crate) const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

/// 推给前端的统一桥接事件。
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

/// 启动后台事件转发任务：将 `HubPool` 事件桥接到前端，并在 Hub 名称变化时同步持久化到本地列表。
fn spawn_event_forwarder(app: AppHandle, pool: Arc<HubPool>, hubs: Arc<FileHubStore>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "桌面端桥接事件流滞后，通知前端重载活跃会话");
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
                        tracing::warn!(hub = %hub_id, "同步桌面端 Hub 名称失败: {err}");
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

/// 启动 MeshAgent 桌面应用。
pub fn run() {
    let pool = Arc::new(HubPool::new(Arc::new(MeshTransport::client())));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let hubs = Arc::new(FileHubStore::new(
                app.path().app_data_dir()?.join("hubs.json"),
            ));
            app.manage(DesktopState {
                pool: Arc::clone(&pool),
                hubs: Arc::clone(&hubs),
                local_hub: LocalHub::new(),
            });
            app.manage(UpdaterState::default());
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool), hubs);
            Ok(())
        })
        .on_window_event(|window, event| {
            // macOS 关窗只隐藏，保持连接与通知；点 Dock 图标时再显示。
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.label() == MAIN_WINDOW
            {
                api.prevent_close();
                let _ = window.hide();
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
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
            updater::mesh_update_state,
            updater::mesh_update_check,
            updater::mesh_update_install,
            updater::mesh_update_config,
            updater::mesh_set_update_config,
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => app.run(|handle, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } = event
            {
                reveal_main_window(handle);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (handle, event);
        }),
        Err(err) => tracing::error!("MeshAgent 桌面端启动失败: {err}"),
    }
}

#[cfg(target_os = "macos")]
const MAIN_WINDOW: &str = "main";

/// 重新显示主窗口；若窗口已被销毁则按配置重建。
#[cfg(target_os = "macos")]
fn reveal_main_window(handle: &AppHandle) {
    if let Some(window) = handle.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let Some(config) = handle
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW)
        .cloned()
    else {
        return;
    };
    match tauri::WebviewWindowBuilder::from_config(handle, &config).and_then(|b| b.build()) {
        Ok(window) => {
            let _ = window.set_focus();
        }
        Err(err) => tracing::error!("重建主窗口失败: {err}"),
    }
}
