//! MeshAgent 移动原生壳（Android / iOS）：极薄包装层，100% 复用 `mesh-connector` 与共享界面。

pub mod commands;
pub mod notify;
pub mod updater;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mesh_connector::{
    ConnectionProfile, ConnectionState, FileHubStore, HubConnector, HubEvent, HubPool, HubStore,
    sync_hub_name,
};
use mesh_protocol::EventEnvelope;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tracing_subscriber::EnvFilter;

use crate::commands::{HubConnectionStateDto, MobileState};
use crate::notify::{MobileNotifier, NotifyTarget};
use crate::updater::{UpdaterState, spawn_startup_cleanup};

pub(crate) const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum BridgeEventDto {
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
    #[serde(rename_all = "camelCase")]
    NotificationClicked {
        target: NotifyTarget,
    },
}

fn spawn_event_forwarder(app: AppHandle, pool: Arc<HubPool>, hubs: Arc<FileHubStore>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut synced_names: HashMap<String, String> = HashMap::new();
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "移动端桥接事件流滞后，通知前端重载活跃会话");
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
                                tracing::warn!(hub = %hub_id, "同步移动端 Hub 名称失败: {err}");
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

fn apply_notifier_connection_state(
    connected_hubs: &mut HashSet<String>,
    notifier: &MobileNotifier,
    hub_id: &str,
    state: &ConnectionState,
) {
    match state {
        ConnectionState::Connected { latest_seq, .. } => {
            if connected_hubs.insert(hub_id.to_owned()) {
                notifier.on_connected(hub_id, *latest_seq);
            }
        }
        ConnectionState::Connecting
        | ConnectionState::Disconnected { .. }
        | ConnectionState::Reconnecting { .. } => {
            connected_hubs.remove(hub_id);
        }
    }
}

/// 独立的原生通知消费者：与 WebView 桥接解耦，仅在真正从断开/重连切到已连接时触发 `on_connected`，避免心跳刷新清空补齐窗口。
fn spawn_notifier_listener(app: AppHandle, pool: Arc<HubPool>, notifier: Arc<MobileNotifier>) {
    let mut rx = pool.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut connected_hubs: HashSet<String> = HashSet::new();
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "移动端原生通知事件流滞后，结算已暂存补齐通知并继续监听"
                    );
                    notifier.flush_all_catchups(&app);
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                HubEvent::StateChanged { hub_id, state } => {
                    apply_notifier_connection_state(
                        &mut connected_hubs,
                        &notifier,
                        &hub_id,
                        &state,
                    );
                }
                HubEvent::Envelope { hub_id, envelope } => {
                    notifier.handle_envelope(&app, &hub_id, &envelope);
                }
            }
        }
    });
}

/// 注册原生通知点击监听：仅转发真实定位目标，绝不在点击时自动批准或执行命令。
fn register_notification_action_listener(
    app: AppHandle,
    hubs: Arc<FileHubStore>,
    notifier: Arc<MobileNotifier>,
) {
    let emit_app = app.clone();
    if let Err(err) = app.notification().on_action(move |performed| {
        if let Some(target) = notifier.handle_action_performed(performed, |hub_id| {
            hubs.list()
                .map(|list| list.iter().any(|entry| entry.hub_id == hub_id))
                .unwrap_or(false)
        }) && let Err(emit_err) = emit_app.emit(
            BRIDGE_EVENT_NAME,
            BridgeEventDto::NotificationClicked {
                target: target.clone(),
            },
        ) {
            tracing::warn!("转发移动端通知点击事件失败，已回存待认领槽: {emit_err}");
            notifier.stash_failed_emit(target);
        }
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
            let notifier = Arc::new(MobileNotifier::new());
            app.manage(MobileState {
                pool: Arc::clone(&pool),
                hubs: Arc::clone(&hubs),
                notifier: Arc::clone(&notifier),
            });
            app.manage(UpdaterState::default());
            register_notification_action_listener(
                app.handle().clone(),
                Arc::clone(&hubs),
                Arc::clone(&notifier),
            );
            spawn_startup_cleanup(app.handle().clone());
            spawn_event_forwarder(app.handle().clone(), Arc::clone(&pool), hubs);
            spawn_notifier_listener(app.handle().clone(), Arc::clone(&pool), notifier);
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, tauri::WindowEvent::Destroyed)
                && let Some(state) = window.app_handle().try_state::<MobileState>()
            {
                state.notifier.mark_frontend_loading();
            }
        })
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<MobileState>()
            {
                state.notifier.mark_frontend_loading();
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
            commands::mesh_sync_notify_prefs,
            commands::mesh_take_pending_notification,
            commands::mesh_open_external,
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
    use super::*;
    use mesh_connector::ConnectionVia;
    use mesh_protocol::{Event, ServerInfo};

    fn connected(latest_seq: u64) -> ConnectionState {
        ConnectionState::Connected {
            server: ServerInfo {
                node_id: "h1".into(),
                name: "Mac".into(),
                version: "0.5.31".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/server.log".into(),
            },
            latest_seq,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
        }
    }

    fn done_env(seq: u64, turn_id: &str) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: seq as i64 * 1000,
            session_id: Some("s1".into()),
            event: Event::TurnFinished {
                turn_id: turn_id.into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                external_id: None,
                usage: None,
            },
        }
    }

    #[test]
    fn connecting_transition_rearms_catchup_and_handles_hub_reset_without_breaking_heartbeat() {
        let notifier = MobileNotifier::new();
        let mut connected_hubs = HashSet::new();

        apply_notifier_connection_state(&mut connected_hubs, &notifier, "h1", &connected(10));
        assert_eq!(
            notifier.process_envelope("h1", &done_env(11, "t1")).len(),
            1
        );

        // 心跳刷新重复推 Connected 不得重新开启补齐窗口。
        apply_notifier_connection_state(&mut connected_hubs, &notifier, "h1", &connected(20));
        assert_eq!(
            notifier.process_envelope("h1", &done_env(12, "t2")).len(),
            1
        );

        // 修改网络配置重建连接时，旧连接 Disconnected 被代际号抑制，只收到 Connecting -> Connected。
        apply_notifier_connection_state(
            &mut connected_hubs,
            &notifier,
            "h1",
            &ConnectionState::Connecting,
        );
        apply_notifier_connection_state(&mut connected_hubs, &notifier, "h1", &connected(20));
        assert!(
            notifier
                .process_envelope("h1", &done_env(15, "t-old"))
                .is_empty(),
            "重建连接后的补齐完成事件必须被补齐窗口抑制"
        );
        assert_eq!(
            notifier
                .process_envelope("h1", &done_env(21, "t-live"))
                .len(),
            1
        );

        // Hub 重建后序号倒退，经 Connecting -> Connected 必须复位游标，不能永久静音。
        apply_notifier_connection_state(
            &mut connected_hubs,
            &notifier,
            "h1",
            &ConnectionState::Connecting,
        );
        apply_notifier_connection_state(&mut connected_hubs, &notifier, "h1", &connected(3));
        assert_eq!(
            notifier
                .process_envelope("h1", &done_env(4, "t-reset"))
                .len(),
            1,
            "Hub 序号倒退后应恢复实时通知"
        );
    }
}
