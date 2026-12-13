//! MeshAgent 桌面原生壳（Mac / Windows）：极薄包装层，直接复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod device;
mod editor;
mod file_saves;
pub mod local_hub;
pub mod notify;
pub mod updater;

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mesh_connector::{
    ConnectionProfile, ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool, HubStore,
    sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tracing_subscriber::EnvFilter;

use crate::commands::{DesktopState, HubConnectionStateDto};
use crate::local_hub::LocalHub;
use crate::notify::{NotificationRelay, NotifyTarget, parse_tap};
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
    #[serde(rename_all = "camelCase")]
    NotificationClicked {
        target: NotifyTarget,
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
                        let store = Arc::clone(&hubs);
                        let id = hub_id.clone();
                        let name = server.name.clone();
                        synced_names.insert(hub_id.clone(), server.name.clone());
                        // 落盘含原子重命名与 fsync，交由后台阻塞线程池执行，绝不卡住事件转发任务。
                        tauri::async_runtime::spawn(async move {
                            let res = tokio::task::spawn_blocking(move || {
                                sync_hub_name(store.as_ref(), &id, &name)
                            })
                            .await;
                            if let Ok(Err(err)) = res {
                                tracing::warn!("同步桌面端 Hub 名称失败: {err}");
                            }
                        });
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
            let hubs = Arc::new(FileHubStore::in_app_dir(&app.path().app_data_dir()?));
            let notify = Arc::new(NotificationRelay::default());
            app.manage(DesktopState {
                pool: Arc::clone(&pool),
                hubs: Arc::clone(&hubs),
                local_hub: LocalHub::new(),
                notify: Arc::clone(&notify),
            });
            app.manage(UpdaterState::default());
            app.manage(file_saves::FileSaves::default());
            register_notification_action_handler(app.handle(), Arc::clone(&hubs), notify);
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool), hubs);
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == MAIN_WINDOW
                && matches!(event, tauri::WindowEvent::Destroyed)
                && let Some(state) = window.app_handle().try_state::<DesktopState>()
            {
                state.notify.mark_not_ready();
            }
            #[cfg(target_os = "macos")]
            handle_macos_window_event(window, event);
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .on_page_load(|webview, payload| {
            if webview.label() == MAIN_WINDOW
                && payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<DesktopState>()
            {
                state.notify.mark_not_ready();
            }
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
            commands::mesh_take_pending_notification,
            commands::mesh_sync_notify_prefs,
            commands::mesh_open_external,
            commands::mesh_open_local_path,
            editor::mesh_open_workspace_editor,
            file_saves::mesh_begin_save_file,
            file_saves::mesh_write_save_file_chunk,
            file_saves::mesh_finish_save_file,
            file_saves::mesh_abort_save_file,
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
                let _ = reveal_main_window(handle);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (handle, event);
        }),
        Err(err) => tracing::error!("MeshAgent 桌面端启动失败: {err}"),
    }
}

const MAIN_WINDOW: &str = "main";

/// 注册系统通知点击监听：唤起主窗，并按已配对 Hub 与就绪态转发 `notification_clicked` 或暂存单条待取目标。
fn register_notification_action_handler(
    app: &AppHandle,
    hubs: Arc<FileHubStore>,
    relay: Arc<NotificationRelay>,
) {
    let handle = app.clone();
    if let Err(err) = app.notification().on_action(move |action| {
        let Some(target) = parse_tap(action) else {
            return;
        };
        let ui_handle = handle.clone();
        let ui_hubs = Arc::clone(&hubs);
        let ui_relay = Arc::clone(&relay);
        if let Err(err) = handle.run_on_main_thread(move || {
            let window_existed = reveal_main_window(&ui_handle);
            let Some(target) = target else {
                return;
            };
            let has_hub = ui_hubs
                .list()
                .map(|list| list.iter().any(|entry| entry.hub_id == target.hub_id))
                .unwrap_or(false);
            if !has_hub {
                return;
            }
            if let Some(target) = ui_relay.route(target, window_existed)
                && let Err(err) = ui_handle.emit(
                    BRIDGE_EVENT_NAME,
                    BridgeEventDto::NotificationClicked {
                        target: target.clone(),
                    },
                )
            {
                tracing::warn!("转发通知点击事件失败，暂存待取: {err}");
                ui_relay.stash_failed_emit(target);
            }
        }) {
            tracing::warn!("调度通知点击主线程处理失败: {err}");
        }
    }) {
        tracing::warn!("注册系统通知点击监听失败: {err}");
    }
}

/// macOS 全屏下点红叉关窗时先退出全屏、等待系统 Space 滑出动画彻底结束后再隐藏，
/// 避免直接 `hide()`（或 `tao` 同步清空 `is_fullscreen` 后立即 `hide()`）把用户锁死在黑屏 Space。
#[cfg(target_os = "macos")]
static HIDE_AFTER_FULLSCREEN: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "macos")]
static LAST_RESIZE_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "macos")]
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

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
                LAST_RESIZE_MS.store(now_millis(), Ordering::SeqCst);
                let _ = window.set_fullscreen(false);
                if !already_waiting {
                    let win = window.clone();
                    tauri::async_runtime::spawn(async move {
                        let started = Instant::now();
                        // AppKit 退出全屏 Space 动画约 650~800ms，必须等滑出完成且 Resized 静默后再 hide。
                        let min_wait = Duration::from_millis(850);
                        let max_wait = Duration::from_millis(2500);
                        let settle_quiet_ms: u64 = 220;
                        let mut tick = tokio::time::interval(Duration::from_millis(60));
                        tick.tick().await; // 跳过 t=0 立即触发的首帧
                        while HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst) {
                            tick.tick().await;
                            let elapsed = started.elapsed();
                            if elapsed < min_wait {
                                continue;
                            }
                            let quiet_ms =
                                now_millis().saturating_sub(LAST_RESIZE_MS.load(Ordering::SeqCst));
                            if quiet_ms >= settle_quiet_ms || elapsed >= max_wait {
                                if HIDE_AFTER_FULLSCREEN.swap(false, Ordering::SeqCst) {
                                    let _ = win.hide();
                                }
                                return;
                            }
                        }
                    });
                }
            } else {
                HIDE_AFTER_FULLSCREEN.store(false, Ordering::SeqCst);
                let _ = window.hide();
            }
        }
        tauri::WindowEvent::Resized(_) if HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst) => {
            LAST_RESIZE_MS.store(now_millis(), Ordering::SeqCst);
        }
        _ => {}
    }
}

/// 重新显示并激活主窗口；若窗口已被销毁则按配置重建。返回主窗口原本是否存活。
fn reveal_main_window(handle: &AppHandle) -> bool {
    #[cfg(target_os = "macos")]
    HIDE_AFTER_FULLSCREEN.store(false, Ordering::SeqCst);
    if let Some(window) = handle.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return true;
    }
    let Some(config) = handle
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW)
        .cloned()
    else {
        return false;
    };
    match tauri::WebviewWindowBuilder::from_config(handle, &config).and_then(|b| b.build()) {
        Ok(window) => {
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(err) => tracing::error!("重建主窗口失败: {err}"),
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::NotifyTargetKind;

    #[test]
    fn notification_clicked_event_schema() -> Result<(), Box<dyn std::error::Error>> {
        let target = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: Some("sess-9".into()),
            kind: NotifyTargetKind::Done,
            turn_id: Some("turn-3".into()),
            request_id: None,
        };
        assert_eq!(
            serde_json::to_value(BridgeEventDto::NotificationClicked { target })?,
            serde_json::json!({
                "kind": "notification_clicked",
                "target": { "hubId": "hub-1", "sessionId": "sess-9", "kind": "done", "turnId": "turn-3" }
            })
        );
        Ok(())
    }
}
