//! MeshAgent 移动原生壳（Android / iOS）：极薄平台层，聚焦后台通知 Intent 桥接与 APK 更新。

pub mod commands;
pub mod notify;
#[path = "../../../tauri_shared.rs"]
pub mod tauri_shared;
pub mod ui_bundle;
pub mod updater;

#[cfg(all(unix, any(target_os = "android", test)))]
use std::path::Path;
use std::sync::Arc;

use mesh_connector::notify::{NotifyEngine, run_notify_consumer};
use mesh_connector::{
    BRIDGE_EVENT_NAME, ConnectionProfile, FileHubStore, HTML_PREVIEW_SCHEME, HtmlPreviewStore,
    HubClient, HubPool, run_event_forwarder,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

#[cfg(target_os = "android")]
use crate::commands::ActivityRequestAction;
use crate::commands::{ActivityMountState, MobileState};
use crate::tauri_shared::{
    build_html_preview_response, emit_notification_click, init_tracing, navigation_guard_plugin,
};
use crate::ui_bundle::ActiveMobileUiBundle;
use crate::updater::{UpdaterState, mobile_app_version, spawn_startup_cleanup};

/// 注册原生通知点击监听：仅转发真实定位目标，绝不在点击时自动批准或执行命令。
fn register_notification_action_listener(
    app: AppHandle,
    hubs: Arc<FileHubStore>,
    notifier: Arc<NotifyEngine>,
) {
    let emit_app = app.clone();
    if let Err(err) = app.notification().on_action(move |performed| {
        let notifier = Arc::clone(&notifier);
        let hubs = Arc::clone(&hubs);
        let emit_app = emit_app.clone();
        let performed = performed.clone();
        // has_hub 即便缓存命中也要读取文件元数据，不能占用插件回调线程。
        tauri::async_runtime::spawn_blocking(move || {
            if let Some(target) = notify::handle_action_performed(&notifier, &performed, |hub_id| {
                hubs.has_hub(hub_id)
            }) {
                emit_notification_click(&emit_app, target, |stale| {
                    notifier.stash_failed_emit(stale);
                });
            }
        });
    }) {
        tracing::warn!("注册移动端通知点击监听失败: {err}");
    }
}

#[cfg(all(unix, any(target_os = "android", test)))]
const NET_WAKE_SOCK_NAME: &str = "net-wake.sock";
#[cfg(all(unix, any(target_os = "android", test)))]
const NET_WAKE_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);
const MAIN_WINDOW: &str = "main";

/// 判断移动端 `ExitRequested` 是否应被拦截：仅拦截窗口销毁触发的 `code == None`，放行显式退出或重启。
const fn should_prevent_mobile_exit(code: Option<i32>) -> bool {
    code.is_none()
}

/// 从应用窗口配置列表中选取主窗口配置（优先 `"main"`，缺失时回退首项）。
fn select_main_window_config(
    windows: &[tauri::utils::config::WindowConfig],
) -> Option<&tauri::utils::config::WindowConfig> {
    windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW)
        .or_else(|| windows.first())
}

/// 解析主窗口真实配置标签（避免多处硬编码 `"main"` 导致配置改名后漂移）。
#[cfg(any(target_os = "android", test))]
fn main_window_label(windows: &[tauri::utils::config::WindowConfig]) -> Option<&str> {
    select_main_window_config(windows).map(|w| w.label.as_str())
}

/// Android 前台保活期间宿主 Activity 销毁后重新拉起时，为新 `MainActivity` 重新挂载主窗口 WebView。
#[cfg(target_os = "android")]
fn attach_main_window_to_activity(handle: &AppHandle, activity_id: i32) {
    let windows = &handle.config().app.windows;
    let Some(cfg) = select_main_window_config(windows) else {
        tracing::error!(
            activity_id,
            "移动端缺少主窗口配置，无法为新 MainActivity 挂载 WebView"
        );
        if let Some(state) = handle.try_state::<MobileState>() {
            state
                .activity_mount
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear_active_if(activity_id);
        }
        return;
    };
    if handle.get_webview_window(&cfg.label).is_some() {
        return;
    }
    let ui_store = handle
        .try_state::<ActiveMobileUiBundle>()
        .map(|s| s.inner().clone())
        .unwrap_or_default();
    if let Err(err) = ui_bundle::build_main_window(handle, cfg, &ui_store, Some(activity_id)) {
        tracing::error!(activity_id, "为新 MainActivity 挂载 WebView 失败: {err}");
        if let Some(state) = handle.try_state::<MobileState>() {
            state
                .activity_mount
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear_active_if(activity_id);
        }
    }
}

/// `net-wake.sock` RAII 清理守卫：绑定后任何配置失败、正常退出或任务 abort 均自动 unlink。
#[cfg(all(unix, any(target_os = "android", test)))]
struct SocketGuard(std::path::PathBuf);

#[cfg(all(unix, any(target_os = "android", test)))]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 判断 Unix `accept()` 报错是否属于不可恢复的监听描述符致命错误。
#[cfg(all(unix, any(target_os = "android", test)))]
fn is_fatal_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::InvalidInput
            | std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::BrokenPipe
    ) || matches!(err.raw_os_error(), Some(9 | 22 | 38 | 88))
}

/// 在应用私有持久化数据目录建立仅本进程可访问的 Unix 域唤醒套接字（避免“清理缓存”删除导致后台失联）：
/// Android 后台/息屏或 Activity 销毁导致 WebView JS 冻结时，原生网络监听仍可直接唤醒 `HubPool`。
#[cfg(all(unix, any(target_os = "android", test)))]
fn spawn_network_wake_listener(
    data_dir: &Path,
    pool: Arc<HubPool>,
) -> std::io::Result<tauri::async_runtime::JoinHandle<()>> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match std::fs::symlink_metadata(data_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "数据目录不能是符号链接或非目录",
            ));
        }
        Ok(meta) => {
            if (meta.permissions().mode() & 0o7777) != 0o700 {
                std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(data_dir)?;
        }
        Err(err) => return Err(err),
    }
    let sock_path = data_dir.join(NET_WAKE_SOCK_NAME);
    // 必须使用 symlink_metadata 检测并清理旧文件或悬空软链，防止 bind() 跟随悬空软链落盘。
    match std::fs::symlink_metadata(&sock_path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "唤醒套接字路径已被目录占用",
            ));
        }
        Ok(_) => {
            std::fs::remove_file(&sock_path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let std_listener = std::os::unix::net::UnixListener::bind(&sock_path)?;
    let sock_guard = SocketGuard(sock_path.clone());
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    std_listener.set_nonblocking(true)?;
    Ok(tauri::async_runtime::spawn(async move {
        let _sock_guard = sock_guard;
        let listener = match tokio::net::UnixListener::from_std(std_listener) {
            Ok(listener) => listener,
            Err(err) => {
                tracing::warn!("转换移动端切网唤醒监听失败: {err}");
                return;
            }
        };
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    drop(stream);
                    pool.wake_active();
                }
                Err(err) if is_fatal_accept_error(&err) => {
                    tracing::error!("移动端切网唤醒监听遭遇致命错误，停止监听: {err}");
                    break;
                }
                Err(err) => {
                    tracing::warn!("移动端切网唤醒监听 accept 瞬时失败，稍后重试: {err}");
                    tokio::time::sleep(NET_WAKE_RETRY_BACKOFF).await;
                }
            }
        }
    }))
}

/// 启动 MeshAgent 移动端应用（Android / iOS 统一入口）。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_tracing();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let protocol_preview = Arc::clone(&html_preview);

    let app = tauri::Builder::default()
        .plugin(navigation_guard_plugin())
        .register_uri_scheme_protocol(HTML_PREVIEW_SCHEME, move |_ctx, request| {
            build_html_preview_response(&protocol_preview, &request)
        })
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let data_dir = app.path().app_data_dir()?;
            let hubs = Arc::new(FileHubStore::in_app_dir(&data_dir));
            #[cfg(target_os = "android")]
            {
                if let Err(err) = spawn_network_wake_listener(&data_dir, Arc::clone(&pool)) {
                    tracing::warn!("启动移动端原生切网唤醒监听失败: {err}");
                }
            }
            let notifier = Arc::new(NotifyEngine::new());
            let active_session = Arc::new(notify::ActiveSessionTracker::default());
            app.manage(notify::MobileNotifyQueue::spawn(app.handle().clone()));
            app.manage(MobileState {
                app: app.handle().clone(),
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                notifier: Arc::clone(&notifier),
                active_session: Arc::clone(&active_session),
                activity_mount: std::sync::Mutex::new(ActivityMountState::default()),
            });
            notify::purge_stale_alerts(app.handle());
            app.manage(Arc::clone(&html_preview));
            app.manage(UpdaterState::default());
            let ui_store = ActiveMobileUiBundle::default();
            ui_store.load_on_startup(&data_dir, &mobile_app_version(app.handle()));
            app.manage(ui_store.clone());
            if let Some(cfg) = select_main_window_config(&app.config().app.windows) {
                #[cfg(target_os = "android")]
                let _ = ui_bundle::build_main_window(app.handle(), cfg, &ui_store, None)?;
                #[cfg(not(target_os = "android"))]
                let _ = ui_bundle::build_main_window(app.handle(), cfg, &ui_store)?;
            }
            register_notification_action_listener(
                app.handle().clone(),
                Arc::clone(&hubs),
                Arc::clone(&notifier),
            );
            spawn_startup_cleanup(app.handle().clone());

            let forward_app = app.handle().clone();
            tauri::async_runtime::spawn(run_event_forwarder(
                Arc::clone(&pool),
                hubs,
                move |event| {
                    let _ = forward_app.emit(BRIDGE_EVENT_NAME, event);
                },
            ));

            let notify_app = app.handle().clone();
            let dismiss_app = app.handle().clone();
            let notify_engine = Arc::clone(&notifier);
            let notify_active = Arc::clone(&active_session);
            tauri::async_runtime::spawn(run_notify_consumer(
                Arc::clone(&pool),
                Arc::clone(&notifier),
                move |payload, context| {
                    notify::deliver(
                        notify_app.clone(),
                        Arc::clone(&notify_engine),
                        Arc::clone(&notify_active),
                        payload,
                        context,
                    )
                },
                move |ids| {
                    notify::cancel_ids(&dismiss_app, ids);
                    std::future::ready(())
                },
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            let Some(state) = window.app_handle().try_state::<MobileState>() else {
                return;
            };
            match event {
                tauri::WindowEvent::Focused(focused) => {
                    state.active_session.set_focused(*focused);
                    if *focused && state.active_session.is_foreground() {
                        let mut ids = state.notifier.dismiss_informational();
                        let refreshed = if let Some((hub, sid)) = state.active_session.current() {
                            let (sess_ids, refreshed) = state.notifier.dismiss_session(&hub, &sid);
                            ids.extend(sess_ids);
                            refreshed
                        } else {
                            Vec::new()
                        };
                        notify::cancel_ids(window.app_handle(), ids);
                        notify::refresh_summaries(window.app_handle(), refreshed);
                    }
                }
                #[cfg(mobile)]
                tauri::WindowEvent::Suspended => {
                    state.active_session.set_resumed(false);
                }
                #[cfg(mobile)]
                tauri::WindowEvent::Resumed => {
                    state.active_session.set_resumed(true);
                    if state.active_session.is_foreground() {
                        let mut ids = state.notifier.dismiss_informational();
                        let refreshed = if let Some((hub, sid)) = state.active_session.current() {
                            let (sess_ids, refreshed) = state.notifier.dismiss_session(&hub, &sid);
                            ids.extend(sess_ids);
                            refreshed
                        } else {
                            Vec::new()
                        };
                        notify::cancel_ids(window.app_handle(), ids);
                        notify::refresh_summaries(window.app_handle(), refreshed);
                    }
                }
                tauri::WindowEvent::Destroyed => {
                    // Android 非配置变更销毁后，保活重建新 Activity 时 tao 会吞掉首次 Resumed；
                    // 此处对齐 Default 将 resumed 置回 true，仅靠 focused=false 与 clear() 防止无焦点误静默。
                    state.active_session.set_resumed(true);
                    state.active_session.set_focused(false);
                    state.active_session.clear();
                    state.notifier.mark_not_ready();
                    if let Some(preview) = window.app_handle().try_state::<Arc<HtmlPreviewStore>>()
                    {
                        preview.clear();
                    }
                    #[cfg(target_os = "android")]
                    if main_window_label(&window.app_handle().config().app.windows)
                        == Some(window.label())
                    {
                        let pending = state
                            .activity_mount
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .on_main_window_destroyed();
                        if let Some(pending_id) = pending {
                            let app = window.app_handle().clone();
                            let label = window.label().to_owned();
                            if let Err(err) = window.app_handle().run_on_main_thread(move || {
                                let has_main = app.get_webview_window(&label).is_some();
                                let next = app.try_state::<MobileState>().and_then(|s| {
                                    s.activity_mount
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .take_pending_for_mount(has_main)
                                });
                                if let Some(next_id) = next {
                                    attach_main_window_to_activity(&app, next_id);
                                }
                            }) {
                                tracing::warn!("调度重建主窗口失败，清理 pending 防死锁: {err}");
                                state
                                    .activity_mount
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clear_pending_if(pending_id);
                            }
                        }
                    }
                }
                _ => {}
            }
        })
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started {
                if let Some(preview) = webview.try_state::<Arc<HtmlPreviewStore>>() {
                    preview.clear();
                }
                if let Some(state) = webview.try_state::<MobileState>() {
                    state.active_session.clear();
                    state.notifier.mark_not_ready();
                    #[cfg(target_os = "android")]
                    let _ = webview.eval(
                        r#"try{window.MeshAndroidBridge&&window.MeshAndroidBridge.postMessage&&window.MeshAndroidBridge.postMessage('{"id":0,"method":"abortAllSaveFiles","args":{}}')}catch(e){}"#,
                    );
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
            commands::mesh_diagnose_hub_network,
            commands::mesh_send_command,
            commands::mesh_sync_notify_prefs,
            commands::mesh_set_active_session,
            commands::mesh_dismiss_session_notifications,
            commands::mesh_take_pending_notification,
            commands::mesh_register_html_preview,
            commands::mesh_revoke_html_preview,
            updater::mesh_update_state,
            updater::mesh_update_check,
            updater::mesh_update_install,
            updater::mesh_update_config,
            updater::mesh_set_update_config,
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => app.run(|handle, event| match event {
            tauri::RunEvent::ExitRequested { code, api, .. }
                if should_prevent_mobile_exit(code) =>
            {
                api.prevent_exit();
            }
            tauri::RunEvent::Exit => {
                if let Some(q) = handle.try_state::<notify::MobileNotifyQueue>() {
                    q.shutdown();
                }
            }
            #[cfg(target_os = "android")]
            tauri::RunEvent::ActivityRequested { activity_id, .. } => {
                let Some(label) =
                    main_window_label(&handle.config().app.windows).map(str::to_owned)
                else {
                    tracing::error!(activity_id, "移动端缺少主窗口配置，跳过挂载");
                    return;
                };
                let existing = handle.get_webview_window(&label);
                let action = handle
                    .try_state::<MobileState>()
                    .map(|state| {
                        state
                            .activity_mount
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .on_activity_requested(existing.is_some(), activity_id)
                    })
                    .unwrap_or(ActivityRequestAction::MountNow);
                match action {
                    ActivityRequestAction::MountNow => {
                        attach_main_window_to_activity(handle, activity_id);
                    }
                    ActivityRequestAction::WaitForDestroy { close_existing } => {
                        tracing::info!(
                            activity_id,
                            close_existing,
                            "旧主窗口尚未销毁，暂存新 Activity 待销毁后重建挂载"
                        );
                        if close_existing
                            && let Some(win) = existing
                            && let Err(err) = win.close()
                        {
                            tracing::warn!(
                                activity_id,
                                "请求关闭旧主窗口失败，回滚 pending 防死锁: {err}"
                            );
                            if let Some(state) = handle.try_state::<MobileState>() {
                                state
                                    .activity_mount
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .clear_pending_if(activity_id);
                            }
                        }
                    }
                }
            }
            _ => {}
        }),
        Err(err) => tracing::error!("MeshAgent 移动端启动失败: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_main_window_config_prefers_main_and_falls_back_to_first() {
        assert!(select_main_window_config(&[]).is_none());

        let secondary = tauri::utils::config::WindowConfig {
            label: "secondary".into(),
            ..Default::default()
        };
        let main = tauri::utils::config::WindowConfig {
            label: "main".into(),
            ..Default::default()
        };
        let both = [secondary.clone(), main];
        let picked = select_main_window_config(&both).expect("选中 main");
        assert_eq!(picked.label, "main");

        let only_secondary = [secondary];
        let fallback = select_main_window_config(&only_secondary).expect("回退首项");
        assert_eq!(fallback.label, "secondary");
        assert_eq!(main_window_label(&only_secondary), Some("secondary"));

        assert!(should_prevent_mobile_exit(None));
        assert!(!should_prevent_mobile_exit(Some(0)));
        assert!(!should_prevent_mobile_exit(Some(1)));
        assert!(include_str!("../tauri.conf.json").contains(r#""label": "main""#));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn network_wake_socket_binds_with_private_mode_and_accepts_signal() {
        let dir =
            std::env::temp_dir().join(format!("mesh-mobile-wake-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
        let task = spawn_network_wake_listener(&dir, Arc::clone(&pool)).expect("绑定唤醒套接字");
        let sock_path = dir.join(NET_WAKE_SOCK_NAME);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&sock_path)
                .expect("权限")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(
            tokio::net::UnixStream::connect(&sock_path)
                .await
                .expect("连接"),
        );
        task.abort();
        let _ = task.await;
        assert!(!sock_path.exists(), "abort 后 SocketGuard 必须清理套接字");
        std::fs::create_dir_all(&dir).expect("创建宽松目录");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("放宽权限");
        let tight_task = spawn_network_wake_listener(&dir, Arc::clone(&pool)).expect("收紧权限");
        assert_eq!(
            std::fs::metadata(&dir).expect("权限").permissions().mode() & 0o777,
            0o700
        );
        tight_task.abort();
        let _ = tight_task.await;
        assert!(!sock_path.exists(), "abort 后 SocketGuard 必须清理套接字");
        let _ = std::fs::remove_dir_all(&dir);

        // 悬空符号链接必须被清理且绝不穿透创建目标套接字。
        let dangling_target =
            std::env::temp_dir().join(format!("mesh-mobile-wake-target-{}", std::process::id()));
        let _ = std::fs::remove_file(&dangling_target);
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        std::os::unix::fs::symlink(&dangling_target, &sock_path).expect("创建悬空软链");
        let task2 = spawn_network_wake_listener(&dir, Arc::clone(&pool)).expect("覆盖悬空软链");
        assert!(!dangling_target.exists(), "不得跟随悬空软链创建目标文件");
        assert!(
            !std::fs::symlink_metadata(&sock_path)
                .expect("读取新套接字元数据")
                .file_type()
                .is_symlink()
        );
        task2.abort();

        // 符号链接缓存目录必须被拒绝。
        let sym_dir =
            std::env::temp_dir().join(format!("mesh-mobile-wake-symdir-{}", std::process::id()));
        let _ = std::fs::remove_file(&sym_dir);
        std::os::unix::fs::symlink(&dir, &sym_dir).expect("创建目录软链");
        assert!(spawn_network_wake_listener(&sym_dir, pool).is_err());
        let _ = std::fs::remove_file(&sym_dir);
        let _ = std::fs::remove_file(&dangling_target);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
