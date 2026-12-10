//! MeshAgent 桌面原生壳（Mac / Windows）：极薄包装层，直接复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod device;
pub mod local_hub;
pub mod updater;

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use mesh_connector::{
    ConnectionProfile, ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool,
    sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tracing_subscriber::EnvFilter;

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

/// 启动后台事件转发任务：将 `HubPool` 事件桥接到前端，并在 Hub 名称实际变更时同步持久化。
fn spawn_event_forwarder(app: AppHandle, pool: Arc<HubPool>, hubs: Arc<FileHubStore>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut synced_names: HashMap<String, String> = HashMap::new();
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
                        && synced_names.get(&hub_id).map(String::as_str)
                            != Some(server.name.as_str())
                    {
                        match sync_hub_name(hubs.as_ref(), &hub_id, &server.name) {
                            Ok(_) => {
                                synced_names.insert(hub_id.clone(), server.name.clone());
                            }
                            Err(err) => {
                                tracing::warn!(hub = %hub_id, "同步桌面端 Hub 名称失败: {err}");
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

/// 启动 MeshAgent 桌面应用。
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));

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
            #[cfg(target_os = "macos")]
            handle_macos_window_event(window, event);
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
            commands::mesh_open_local_path,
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

/// macOS 全屏下点红叉关窗时先退出全屏、退出完成后再隐藏，避免直接 `hide()` 把系统锁死在空白黑屏 Space。
#[cfg(target_os = "macos")]
static HIDE_AFTER_FULLSCREEN: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn handle_macos_window_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    if window.label() != MAIN_WINDOW {
        return;
    }
    match event {
        tauri::WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            if window.is_fullscreen().unwrap_or(false) {
                let already_waiting = HIDE_AFTER_FULLSCREEN.swap(true, Ordering::SeqCst);
                let _ = window.set_fullscreen(false);
                if !already_waiting {
                    let win = window.clone();
                    tauri::async_runtime::spawn(async move {
                        let deadline = Instant::now() + Duration::from_secs(3);
                        let mut tick = tokio::time::interval(Duration::from_millis(50));
                        while HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst)
                            && Instant::now() < deadline
                        {
                            tick.tick().await;
                            if !win.is_fullscreen().unwrap_or(false) {
                                if HIDE_AFTER_FULLSCREEN.swap(false, Ordering::SeqCst) {
                                    let _ = win.hide();
                                }
                                return;
                            }
                        }
                        HIDE_AFTER_FULLSCREEN.store(false, Ordering::SeqCst);
                    });
                }
            } else {
                HIDE_AFTER_FULLSCREEN.store(false, Ordering::SeqCst);
                let _ = window.hide();
            }
        }
        tauri::WindowEvent::Resized(_)
            if HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst)
                && !window.is_fullscreen().unwrap_or(false)
                && HIDE_AFTER_FULLSCREEN.swap(false, Ordering::SeqCst) =>
        {
            let _ = window.hide();
        }
        _ => {}
    }
}

/// 重新显示主窗口；若窗口已被销毁则按配置重建。
#[cfg(target_os = "macos")]
fn reveal_main_window(handle: &AppHandle) {
    HIDE_AFTER_FULLSCREEN.store(false, Ordering::SeqCst);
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
