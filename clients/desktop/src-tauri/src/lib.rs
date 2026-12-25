//! MeshAgent 桌面原生壳（macOS / Windows / Linux）：极薄平台层，聚焦窗口管理、本地 Hub、外部编辑器与桌面通知/更新。

pub mod commands;
mod editor;
mod file_saves;
pub mod local_hub;
pub mod notify;
#[path = "../../../tauri_shared.rs"]
pub mod tauri_shared;
pub mod updater;
mod window_state;

use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use mesh_connector::{
    BRIDGE_EVENT_NAME, BridgeEventDto, ConnectionProfile, FileHubStore, HTML_PREVIEW_SCHEME,
    HtmlPreviewStore, HubClient, HubPool, run_event_forwarder,
};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::DesktopState;
use crate::local_hub::{LocalHub, LocalHubOptions};
use crate::notify::{DesktopNotifier, NotificationRelay};
use crate::tauri_shared::{
    app_version, build_html_preview_response, init_tracing, is_allowed_main_navigation,
    navigation_guard_plugin,
};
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

/// 启动 MeshAgent 桌面应用。
pub fn run() {
    init_tracing();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let protocol_preview = Arc::clone(&html_preview);

    let builder = tauri::Builder::default()
        .plugin(navigation_guard_plugin())
        .register_uri_scheme_protocol(HTML_PREVIEW_SCHEME, move |_ctx, request| {
            build_html_preview_response(&protocol_preview, &request)
        });
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_notification::init());
    let app = builder
        .plugin(
            tauri_plugin_updater::Builder::new()
                .pubkey(mesh_updater::EMBEDDED_PUBKEY)
                .build(),
        )
        .setup(move |app| {
            let app_data_dir = app.path().app_data_dir()?;
            let hubs = Arc::new(FileHubStore::in_app_dir(&app_data_dir));
            let window_state = window_state::WindowStateManager::in_app_dir(&app_data_dir);
            if let Some(main_win) = app.get_webview_window(MAIN_WINDOW) {
                window_state.restore(&main_win);
            }
            app.manage(window_state);
            let notify = Arc::new(NotificationRelay::default());
            let notifier =
                DesktopNotifier::init(app.handle(), Arc::clone(&hubs), Arc::clone(&notify));
            let forward_notifier = Arc::clone(&notifier);
            app.manage(DesktopState {
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                local_hub: LocalHub::with_options(LocalHubOptions {
                    app_version: Some(app_version(app.handle())),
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
                    match &event {
                        BridgeEventDto::Envelope { hub_id, envelope } => {
                            forward_notifier.handle_events(hub_id, std::slice::from_ref(envelope));
                        }
                        BridgeEventDto::EnvelopeBatch { hub_id, envelopes } => {
                            forward_notifier.handle_events(hub_id, envelopes);
                        }
                        _ => {}
                    }
                    let _ = forward_app.emit(BRIDGE_EVENT_NAME, event);
                },
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == MAIN_WINDOW {
                if matches!(event, tauri::WindowEvent::Destroyed) {
                    if let Some(ws) = window
                        .app_handle()
                        .try_state::<Arc<window_state::WindowStateManager>>()
                    {
                        ws.mark_unrestored();
                    }
                    reset_main_window_session(window.app_handle());
                }
                #[cfg(target_os = "macos")]
                let hide_in_flight = HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst);
                #[cfg(not(target_os = "macos"))]
                let hide_in_flight = false;
                if matches!(event, tauri::WindowEvent::Focused(true)) && !hide_in_flight {
                    updater::notify_window_resumed(window.app_handle());
                    if let Some(state) = window.app_handle().try_state::<DesktopState>() {
                        state.notifier.dismiss_informational();
                    }
                }
                if !hide_in_flight
                    && let Some(ws) = window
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
            commands::mesh_dismiss_session_notifications,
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
            tauri::RunEvent::ExitRequested { .. } => {
                if let Some(ws) = handle.try_state::<Arc<window_state::WindowStateManager>>() {
                    ws.flush_now();
                }
            }
            tauri::RunEvent::Exit => {
                if let Some(ws) = handle.try_state::<Arc<window_state::WindowStateManager>>() {
                    ws.flush_now();
                }
                if let Some(saves) = handle.try_state::<file_saves::FileSaves>() {
                    saves.abort_all_blocking();
                }
            }
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen {
                has_visible_windows,
                ..
            } => {
                let cancelled_hide = cancel_pending_fullscreen_hide();
                if !has_visible_windows || cancelled_hide {
                    updater::notify_window_resumed(handle);
                    let _ = reveal_main_window(handle);
                }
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
static HIDE_GENERATION: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
static LAST_RESIZE_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

#[cfg(target_os = "macos")]
fn monotonic_millis() -> u64 {
    let origin = MONOTONIC_EPOCH.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// 取消尚未执行的退出全屏后延迟隐藏任务并推进世代号，防止旧任务在主窗口重新打开后再将其藏掉；返回此前是否存在挂起的延迟隐藏。
#[cfg(target_os = "macos")]
fn cancel_pending_fullscreen_hide() -> bool {
    let was_pending = HIDE_AFTER_FULLSCREEN.swap(false, Ordering::SeqCst);
    HIDE_GENERATION.fetch_add(1, Ordering::SeqCst);
    was_pending
}

#[cfg(target_os = "macos")]
fn try_commit_fullscreen_hide(expected_gen: u64) -> bool {
    HIDE_GENERATION.load(Ordering::SeqCst) == expected_gen
        && HIDE_AFTER_FULLSCREEN.swap(false, Ordering::SeqCst)
}

#[cfg(target_os = "macos")]
fn should_wait_fullscreen_hide(in_fullscreen: bool, hide_in_flight: bool) -> bool {
    in_fullscreen || hide_in_flight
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
            let in_fullscreen = window.is_fullscreen().unwrap_or(false);
            let hide_in_flight = HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst);
            // 退出全屏动画期间 tao 已同步清空 is_fullscreen，若仅判 in_fullscreen 会二次关窗落入立即 hide() 触发黑屏 Space。
            if should_wait_fullscreen_hide(in_fullscreen, hide_in_flight) {
                let already_waiting = HIDE_AFTER_FULLSCREEN.swap(true, Ordering::SeqCst);
                LAST_RESIZE_MS.store(monotonic_millis(), Ordering::SeqCst);
                if in_fullscreen {
                    let _ = window.set_fullscreen(false);
                }
                if !already_waiting {
                    let generation = HIDE_GENERATION
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1);
                    let win = window.clone();
                    tauri::async_runtime::spawn(async move {
                        let started = Instant::now();
                        // AppKit 退出全屏 Space 动画约 650~800ms，必须等滑出完成且 Resized 静默后再 hide。
                        let min_wait = Duration::from_millis(850);
                        let max_wait = Duration::from_millis(2500);
                        let settle_quiet_ms: u64 = 220;
                        let mut tick = tokio::time::interval(Duration::from_millis(60));
                        tick.tick().await;
                        while HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst)
                            && HIDE_GENERATION.load(Ordering::SeqCst) == generation
                        {
                            tick.tick().await;
                            let elapsed = started.elapsed();
                            if elapsed < min_wait {
                                continue;
                            }
                            let quiet_ms = monotonic_millis()
                                .saturating_sub(LAST_RESIZE_MS.load(Ordering::SeqCst));
                            if quiet_ms >= settle_quiet_ms || elapsed >= max_wait {
                                let win_for_hide = win.clone();
                                let _ = win.run_on_main_thread(move || {
                                    if try_commit_fullscreen_hide(generation) {
                                        let _ = win_for_hide.hide();
                                    }
                                });
                                return;
                            }
                        }
                    });
                }
            } else {
                let _ = cancel_pending_fullscreen_hide();
                let _ = window.hide();
            }
        }
        tauri::WindowEvent::Resized(_) if HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst) => {
            LAST_RESIZE_MS.store(monotonic_millis(), Ordering::SeqCst);
        }
        _ => {}
    }
}

/// 重新显示并激活主窗口；若窗口已被销毁则按配置重建。返回主窗口原本是否存活。
pub(crate) fn reveal_main_window(handle: &AppHandle) -> bool {
    #[cfg(target_os = "macos")]
    let _ = cancel_pending_fullscreen_hide();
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
    match tauri::WebviewWindowBuilder::from_config(handle, &config)
        .and_then(|b| b.on_navigation(is_allowed_main_navigation).build())
    {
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn fullscreen_hide_generation_blocks_stale_hide_after_reveal() {
        let first = monotonic_millis();
        let second = monotonic_millis();
        assert!(second >= first);

        HIDE_AFTER_FULLSCREEN.store(true, Ordering::SeqCst);
        let gen1 = HIDE_GENERATION
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        // 模拟用户重新唤起主窗口：取消并推进世代号。
        let _ = cancel_pending_fullscreen_hide();
        // 旧异步任务到期提交必须被拒绝。
        assert!(!try_commit_fullscreen_hide(gen1));

        // 即使再次发起新一轮全屏隐藏，上一轮世代号仍不得生效。
        HIDE_AFTER_FULLSCREEN.store(true, Ordering::SeqCst);
        let gen2 = HIDE_GENERATION
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        assert!(!try_commit_fullscreen_hide(gen1));
        assert!(try_commit_fullscreen_hide(gen2));
        assert!(!HIDE_AFTER_FULLSCREEN.load(Ordering::SeqCst));
    }

    #[test]
    fn second_close_during_fullscreen_exit_stays_in_wait_branch() {
        assert!(should_wait_fullscreen_hide(true, false));
        assert!(should_wait_fullscreen_hide(false, true));
        assert!(should_wait_fullscreen_hide(true, true));
        assert!(!should_wait_fullscreen_hide(false, false));
    }
}
