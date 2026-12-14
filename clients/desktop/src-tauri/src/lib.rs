//! MeshAgent 桌面原生壳（Mac / Windows）：极薄平台层，聚焦窗口管理、本地 Hub、外部编辑器与桌面通知/更新。

pub mod commands;
pub mod device;
mod editor;
mod file_saves;
pub mod local_hub;
pub mod notify;
pub mod updater;

use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mesh_connector::{
    BRIDGE_EVENT_NAME, BridgeEventDto, ConnectionProfile, FileHubStore, HubClient, HubPool,
    run_event_forwarder,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tracing_subscriber::EnvFilter;

use crate::commands::DesktopState;
use crate::local_hub::LocalHub;
use crate::notify::{NotificationRelay, parse_tap};
use crate::updater::UpdaterState;

const MAIN_WINDOW: &str = "main";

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
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                local_hub: LocalHub::new(),
                notify: Arc::clone(&notify),
            });
            app.manage(UpdaterState::default());
            app.manage(file_saves::FileSaves::default());
            register_notification_action_handler(app.handle(), Arc::clone(&hubs), notify);
            let forward_app = app.handle().clone();
            tauri::async_runtime::spawn(run_event_forwarder(
                Arc::clone(&pool),
                hubs,
                move |event| {
                    let _ = forward_app.emit(BRIDGE_EVENT_NAME, event);
                },
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == MAIN_WINDOW && matches!(event, tauri::WindowEvent::Destroyed) {
                if let Some(state) = window.app_handle().try_state::<DesktopState>() {
                    state.notify.mark_not_ready();
                }
                if let Some(saves) = window.app_handle().try_state::<file_saves::FileSaves>() {
                    let saves = saves.inner().clone();
                    tauri::async_runtime::spawn(async move {
                        saves.abort_all().await;
                    });
                }
            }
            #[cfg(target_os = "macos")]
            handle_macos_window_event(window, event);
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .on_page_load(|webview, payload| {
            if webview.label() == MAIN_WINDOW
                && payload.event() == tauri::webview::PageLoadEvent::Started
            {
                if let Some(state) = webview.try_state::<DesktopState>() {
                    state.notify.mark_not_ready();
                }
                if let Some(saves) = webview.try_state::<file_saves::FileSaves>() {
                    let saves = saves.inner().clone();
                    tauri::async_runtime::spawn(async move {
                        saves.abort_all().await;
                    });
                }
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

/// 注册系统通知点击监听：在后台线程先完成已配对 Hub 白名单核验，主线程仅执行唤窗与事件转发，绝不阻塞 UI 线程。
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
        let valid_target = target.filter(|t| hubs.has_hub(&t.hub_id));
        let ui_handle = handle.clone();
        let ui_relay = Arc::clone(&relay);
        if let Err(err) = handle.run_on_main_thread(move || {
            let window_existed = reveal_main_window(&ui_handle);
            let Some(target) = valid_target else {
                return;
            };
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
                        tick.tick().await;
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
