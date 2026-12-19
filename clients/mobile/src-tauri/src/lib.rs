//! MeshAgent 移动原生壳（Android / iOS）：极薄平台层，聚焦后台通知 Intent 桥接与 APK 更新。

pub mod commands;
pub mod notify;
pub mod updater;

#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;

use mesh_connector::notify::{NotifyEngine, run_notify_consumer};
use mesh_connector::{
    BRIDGE_EVENT_NAME, BridgeEventDto, ConnectionProfile, FileHubStore, HTML_PREVIEW_CSP,
    HTML_PREVIEW_SCHEME, HtmlPreviewStore, HubClient, HubPool, run_event_forwarder,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tracing_subscriber::EnvFilter;

use crate::commands::MobileState;
use crate::updater::{UpdaterState, spawn_startup_cleanup};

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
            }) && let Err(emit_err) = emit_app.emit(
                BRIDGE_EVENT_NAME,
                BridgeEventDto::NotificationClicked {
                    target: target.clone(),
                },
            ) {
                tracing::warn!("转发移动端通知点击事件失败，已回存待认领槽: {emit_err}");
                notifier.stash_failed_emit(target);
            }
        });
    }) {
        tracing::warn!("注册移动端通知点击监听失败: {err}");
    }
}

#[cfg(unix)]
const NET_WAKE_SOCK_NAME: &str = "net-wake.sock";

/// 在应用私有缓存目录建立仅本进程可访问的 Unix 域唤醒套接字：
/// Android 后台/息屏或 Activity 销毁导致 WebView JS 冻结时，原生网络监听仍可直接唤醒 `HubPool`。
#[cfg(unix)]
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
fn spawn_network_wake_listener(
    cache_dir: &Path,
    pool: Arc<HubPool>,
) -> std::io::Result<tauri::async_runtime::JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(cache_dir)?;
    let sock_path = cache_dir.join(NET_WAKE_SOCK_NAME);
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let std_listener = std::os::unix::net::UnixListener::bind(&sock_path)?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    std_listener.set_nonblocking(true)?;
    Ok(tauri::async_runtime::spawn(async move {
        let Ok(listener) = tokio::net::UnixListener::from_std(std_listener) else {
            return;
        };
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
            pool.wake_active();
        }
    }))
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

/// 启动 MeshAgent 移动端应用（Android / iOS 统一入口）。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let protocol_preview = Arc::clone(&html_preview);

    let app = tauri::Builder::default()
        .register_uri_scheme_protocol(HTML_PREVIEW_SCHEME, move |_ctx, request| {
            build_html_preview_response(&protocol_preview, &request)
        })
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            let data_dir = app.path().app_data_dir()?;
            let hubs = Arc::new(FileHubStore::in_app_dir(&data_dir));
            #[cfg(target_os = "android")]
            {
                let cache_dir = app.path().app_cache_dir()?;
                if let Err(err) = spawn_network_wake_listener(&cache_dir, Arc::clone(&pool)) {
                    tracing::warn!("启动移动端原生切网唤醒监听失败: {err}");
                }
            }
            let notifier = Arc::new(NotifyEngine::new());
            let active_session = Arc::new(notify::ActiveSessionTracker::default());
            app.manage(MobileState {
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                notifier: Arc::clone(&notifier),
                active_session: Arc::clone(&active_session),
            });
            app.manage(Arc::clone(&html_preview));
            app.manage(UpdaterState::default());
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
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            let Some(state) = window.app_handle().try_state::<MobileState>() else {
                return;
            };
            match event {
                tauri::WindowEvent::Focused(focused) => {
                    state.active_session.set_foreground_focused(*focused);
                }
                #[cfg(mobile)]
                tauri::WindowEvent::Suspended => {
                    state.active_session.set_foreground_focused(false);
                }
                #[cfg(mobile)]
                tauri::WindowEvent::Resumed => {
                    state.active_session.set_foreground_focused(true);
                }
                tauri::WindowEvent::Destroyed => {
                    state.active_session.set_foreground_focused(false);
                    state.active_session.clear();
                    state.notifier.mark_not_ready();
                }
                _ => {}
            }
        })
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<MobileState>()
            {
                state.active_session.clear();
                state.notifier.mark_not_ready();
                #[cfg(target_os = "android")]
                let _ = webview.eval(
                    "try{window.MeshAndroidHost&&window.MeshAndroidHost.abortAllSaveFiles&&window.MeshAndroidHost.abortAllSaveFiles()}catch(e){}",
                );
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
            commands::mesh_sync_notify_prefs,
            commands::mesh_set_active_session,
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
        Ok(app) => app.run(|_, _| {}),
        Err(err) => tracing::error!("MeshAgent 移动端启动失败: {err}"),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn network_wake_socket_binds_with_private_mode_and_accepts_signal() {
        let dir =
            std::env::temp_dir().join(format!("mesh-mobile-wake-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
        let task = spawn_network_wake_listener(&dir, pool).expect("绑定唤醒套接字");
        let sock_path = dir.join(NET_WAKE_SOCK_NAME);
        let meta = std::fs::metadata(&sock_path).expect("读取套接字权限");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let stream = tokio::net::UnixStream::connect(&sock_path)
            .await
            .expect("连接唤醒套接字");
        drop(stream);
        task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
