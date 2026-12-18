//! MeshAgent 桌面原生壳（Mac / Windows）：极薄平台层，聚焦窗口管理、本地 Hub、外部编辑器与桌面通知/更新。

pub mod commands;
pub mod device;
mod editor;
mod file_saves;
pub mod local_hub;
pub mod notify;
mod quit_guard;
pub mod updater;
mod window_state;

use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mesh_connector::{
    BRIDGE_EVENT_NAME, ConnectionProfile, FileHubStore, HTML_PREVIEW_CSP, HTML_PREVIEW_SCHEME,
    HtmlPreviewStore, HubClient, HubPool, run_event_forwarder,
};
use tauri::{AppHandle, Emitter, Manager};
use tracing_subscriber::EnvFilter;

use crate::commands::DesktopState;
use crate::local_hub::{LocalHub, LocalHubOptions};
use crate::notify::{DesktopNotifier, NotificationRelay};
use crate::updater::UpdaterState;

const MAIN_WINDOW: &str = "main";

/// 主窗口销毁或刷新重载时复位前端通知就绪态并回收未完成的流式保存任务。
fn reset_main_window_session(app: &AppHandle) {
    if let Some(state) = app.try_state::<DesktopState>() {
        state.notify.mark_not_ready();
    }
    if let Some(saves) = app.try_state::<file_saves::FileSaves>() {
        let saves = saves.inner().clone();
        tauri::async_runtime::spawn(async move {
            saves.abort_all().await;
        });
    }
}

/// 为独立 `meshpreview://` 协议构造带断网沙箱 CSP 的响应，避免 HTML 文件预览继承主窗口禁止内联脚本的策略。
fn build_html_preview_response(
    store: &HtmlPreviewStore,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{Method, Response, StatusCode, header};

    if request.method() != Method::GET && request.method() != Method::HEAD {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(b"Method Not Allowed".to_vec())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    }
    let Some(bytes) = store.get(request.uri().path()) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(b"Preview Not Found".to_vec())
            .unwrap_or_else(|_| Response::new(Vec::new()));
    };
    let body = if request.method() == Method::HEAD {
        Vec::new()
    } else {
        bytes
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, HTML_PREVIEW_CSP)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(body)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

/// 启动 MeshAgent 桌面应用。
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let protocol_preview = Arc::clone(&html_preview);

    let builder = tauri::Builder::default()
        .register_uri_scheme_protocol(HTML_PREVIEW_SCHEME, move |_ctx, request| {
            build_html_preview_response(&protocol_preview, &request)
        });
    #[cfg(target_os = "macos")]
    let builder = builder.on_menu_event(quit_guard::handle_macos_menu_event);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_notification::init());
    let app = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(move |app| {
            let app_data_dir = app.path().app_data_dir()?;
            let hubs = Arc::new(FileHubStore::in_app_dir(&app_data_dir));
            let window_state = window_state::WindowStateManager::in_app_dir(&app_data_dir);
            if let Some(main_win) = app.get_webview_window(MAIN_WINDOW) {
                window_state.restore(&main_win);
            }
            app.manage(window_state);
            #[cfg(target_os = "macos")]
            {
                let quit_guard = quit_guard::install_macos_quit_menu(app.handle())?;
                app.manage(quit_guard);
            }
            let notify = Arc::new(NotificationRelay::default());
            let notifier =
                DesktopNotifier::init(app.handle(), Arc::clone(&hubs), Arc::clone(&notify));
            app.manage(DesktopState {
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                local_hub: LocalHub::with_options(LocalHubOptions {
                    app_version: Some(app.package_info().version.to_string()),
                    ..Default::default()
                }),
                notify,
                notifier,
            });
            app.manage(Arc::clone(&html_preview));
            app.manage(UpdaterState::default());
            updater::start_background_scheduler(app.handle().clone());
            app.manage(file_saves::FileSaves::default());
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
            if window.label() == MAIN_WINDOW {
                if matches!(event, tauri::WindowEvent::Destroyed) {
                    reset_main_window_session(window.app_handle());
                }
                if matches!(event, tauri::WindowEvent::Focused(true)) {
                    updater::notify_window_resumed(window.app_handle());
                }
                if let Some(ws) = window
                    .app_handle()
                    .try_state::<Arc<window_state::WindowStateManager>>()
                {
                    ws.handle_event(window, event);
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
                reset_main_window_session(webview.app_handle());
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
            commands::mesh_register_html_preview,
            commands::mesh_revoke_html_preview,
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
        Ok(app) => app.run(|handle, event| match event {
            tauri::RunEvent::ExitRequested { code, .. } => {
                #[cfg(target_os = "macos")]
                if let Some(guard) = handle.try_state::<Arc<quit_guard::QuitGuardState>>() {
                    let _ = guard.allow_exit_requested(code);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = code;
                if let Some(ws) = handle.try_state::<Arc<window_state::WindowStateManager>>() {
                    ws.flush_now();
                }
            }
            tauri::RunEvent::Exit => {
                if let Some(ws) = handle.try_state::<Arc<window_state::WindowStateManager>>() {
                    ws.flush_now();
                }
            }
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } => {
                updater::notify_window_resumed(handle);
                let _ = reveal_main_window(handle);
            }
            _ => {}
        }),
        Err(err) => tracing::error!("MeshAgent 桌面端启动失败: {err}"),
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
            if let Some(ws) = window
                .app_handle()
                .try_state::<Arc<window_state::WindowStateManager>>()
            {
                ws.flush_now();
            }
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
pub(crate) fn reveal_main_window(handle: &AppHandle) -> bool {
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
            if let Some(ws) = handle.try_state::<Arc<window_state::WindowStateManager>>() {
                ws.restore(&window);
            }
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(err) => tracing::error!("重建主窗口失败: {err}"),
    }
    false
}
