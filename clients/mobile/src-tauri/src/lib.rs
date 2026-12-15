//! MeshAgent 移动原生壳（Android / iOS）：极薄平台层，聚焦后台通知 Intent 桥接与 APK 更新。

pub mod commands;
pub mod notify;
pub mod updater;

use std::sync::Arc;

use mesh_connector::notify::{NotifyEngine, run_notify_consumer};
use mesh_connector::{
    BRIDGE_EVENT_NAME, BridgeEventDto, ConnectionProfile, FileHubStore, HubClient, HubPool,
    run_event_forwarder,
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
            let hubs = Arc::new(FileHubStore::in_app_dir(&app.path().app_data_dir()?));
            let notifier = Arc::new(NotifyEngine::new());
            app.manage(MobileState {
                client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
                notifier: Arc::clone(&notifier),
            });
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
            tauri::async_runtime::spawn(run_notify_consumer(
                Arc::clone(&pool),
                Arc::clone(&notifier),
                move |payload, context| {
                    notify::deliver(notify_app.clone(), Arc::clone(&notify_engine), payload, context)
                },
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed)
                && let Some(state) = window.app_handle().try_state::<MobileState>()
            {
                state.notifier.mark_not_ready();
            }
        })
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<MobileState>()
            {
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
            commands::mesh_take_pending_notification,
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
