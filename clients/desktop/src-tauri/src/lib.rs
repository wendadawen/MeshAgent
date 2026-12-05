//! MeshAgent 桌面原生壳（Mac / Windows）：极薄包装层，直接复用 `mesh-connector` 与共享界面。

pub mod daemon;
pub mod notify;

use std::sync::Arc;

use mesh_connector::{
    ConnectionState, HostConfig, HostConnector, HostEvent, HostPool, Notifier,
};
use mesh_protocol::{Command, EventEnvelope, Reply, ServerInfo};
use mesh_transport::LanTransport;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::daemon::{LocalDaemonManager, LocalDaemonStatus};
use crate::notify::DesktopNotifier;

const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

/// 前端传入的主机目标配置（与 `clients/ui/src/bridge/interface.ts` 字段严格对齐）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTargetDto {
    pub host_id: String,
    pub name: String,
    pub lan_urls: Vec<String>,
    pub relay_url: Option<String>,
    pub token: Option<String>,
}

/// 推给前端的连接状态快照（严格强类型，禁止裸 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostConnectionStateDto {
    Disconnected,
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: ServerInfo,
        latest_seq: u64,
        latency_ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Reconnecting {
        attempt: u32,
        last_error: String,
    },
}

impl From<ConnectionState> for HostConnectionStateDto {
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

/// 推给前端的统一桥接事件。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BridgeEventDto {
    #[serde(rename_all = "camelCase")]
    StateChanged {
        host_id: String,
        connection: HostConnectionStateDto,
    },
    #[serde(rename_all = "camelCase")]
    Envelope {
        host_id: String,
        envelope: EventEnvelope,
    },
}

struct DesktopState {
    pool: Arc<HostPool>,
    daemon: Arc<LocalDaemonManager>,
}

#[tauri::command]
async fn mesh_connect(
    state: State<'_, DesktopState>,
    target: HostTargetDto,
) -> Result<(), String> {
    let config = HostConfig {
        host_id: target.host_id,
        name: target.name,
        lan_urls: target.lan_urls,
        relay_url: target.relay_url,
        token: target.token,
    };
    state
        .pool
        .connect(config)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn mesh_disconnect(state: State<'_, DesktopState>, host_id: String) -> Result<(), String> {
    state
        .pool
        .disconnect(&host_id)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn mesh_host_state(
    state: State<'_, DesktopState>,
    host_id: String,
) -> Result<HostConnectionStateDto, String> {
    Ok(state
        .pool
        .state(&host_id)
        .await
        .map(HostConnectionStateDto::from)
        .unwrap_or(HostConnectionStateDto::Disconnected))
}

#[tauri::command]
async fn mesh_send_command(
    state: State<'_, DesktopState>,
    host_id: String,
    command: Command,
) -> Result<Reply, String> {
    state
        .pool
        .send_command(&host_id, command)
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn mesh_local_daemon_status(
    state: State<'_, DesktopState>,
) -> Result<LocalDaemonStatus, String> {
    Ok(state.daemon.status().await)
}

#[tauri::command]
async fn mesh_start_local_daemon(
    state: State<'_, DesktopState>,
) -> Result<HostTargetDto, String> {
    state.daemon.start().await
}

#[tauri::command]
async fn mesh_stop_local_daemon(state: State<'_, DesktopState>) -> Result<(), String> {
    let _ = state.pool.disconnect("local").await;
    state.daemon.stop().await
}

/// 启动后台事件转发任务：将 `HostPool` 事件桥接到前端并触发桌面通知。
fn spawn_event_forwarder(app: AppHandle, pool: Arc<HostPool>, notifier: Arc<DesktopNotifier>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        while let Ok(event) = rx.recv().await {
            match event {
                HostEvent::StateChanged { host_id, state } => {
                    let payload = BridgeEventDto::StateChanged {
                        host_id,
                        connection: HostConnectionStateDto::from(state),
                    };
                    let _ = app.emit(BRIDGE_EVENT_NAME, payload);
                }
                HostEvent::Envelope { host_id, envelope } => {
                    if let mesh_protocol::Event::Notice { title, body, level } = &envelope.event {
                        notifier.notify(title, body, *level, envelope.session_id.as_deref());
                    }
                    let payload = BridgeEventDto::Envelope { host_id, envelope };
                    let _ = app.emit(BRIDGE_EVENT_NAME, payload);
                }
            }
        }
    });
}

/// 启动 MeshAgent 桌面应用。
pub fn run() {
    let transport = Arc::new(LanTransport::new());
    let pool = Arc::new(HostPool::new(transport));
    let daemon = Arc::new(LocalDaemonManager::new());
    let notifier = Arc::new(DesktopNotifier::new());

    let state = DesktopState {
        pool: Arc::clone(&pool),
        daemon,
    };

    let app = tauri::Builder::default()
        .manage(state)
        .setup(move |app| {
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool), Arc::clone(&notifier));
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
            mesh_connect,
            mesh_disconnect,
            mesh_host_state,
            mesh_send_command,
            mesh_local_daemon_status,
            mesh_start_local_daemon,
            mesh_stop_local_daemon,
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
