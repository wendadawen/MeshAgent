use std::time::Duration;

use mesh_protocol::ServerInfo;
use serde_json::json;

use crate::conn::ConnectionProfile;
use crate::notify::NotifyTargetKind;
use crate::traits::{ConnectionVia, HubConfig, NetworkMode};

use super::*;

#[test]
fn bridge_event_and_connection_state_wire_schemas_match_frontend_contract()
-> Result<(), Box<dyn std::error::Error>> {
    let target = NotifyTarget {
        hub_id: "hub-1".into(),
        session_id: Some("sess-9".into()),
        kind: NotifyTargetKind::Done,
        turn_id: Some("turn-3".into()),
        request_id: None,
    };
    assert_eq!(
        serde_json::to_value(BridgeEventDto::NotificationClicked { target })?,
        json!({
            "kind": "notification_clicked",
            "target": { "hubId": "hub-1", "sessionId": "sess-9", "kind": "done", "turnId": "turn-3" }
        })
    );
    let summary =
        NotifyTarget::hub_summary("hub-2", NotifyTargetKind::Approval).ok_or("missing summary")?;
    assert_eq!(
        serde_json::to_value(BridgeEventDto::NotificationClicked { target: summary })?,
        json!({
            "kind": "notification_clicked",
            "target": { "hubId": "hub-2", "kind": "approval" }
        })
    );
    assert_eq!(
        serde_json::to_value(BridgeEventDto::StreamLagged {
            hub_id: None,
            latest_seq: None,
        })?,
        json!({ "kind": "stream_lagged" })
    );
    assert_eq!(
        serde_json::to_value(BridgeEventDto::StreamLagged {
            hub_id: Some("hub-1".into()),
            latest_seq: Some(42),
        })?,
        json!({ "kind": "stream_lagged", "hubId": "hub-1", "latestSeq": 42 })
    );

    let entry = HubEntry {
        hub_id: "hub-1".into(),
        name: "Mac".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: Some("wss://relay.example.com".into()),
        network_mode: NetworkMode::Auto,
    };
    assert_eq!(
        serde_json::to_value(&entry)?,
        json!({
            "hubId": "hub-1",
            "name": "Mac",
            "lanUrls": ["ws://127.0.0.1:1/ws"],
            "relayUrl": "wss://relay.example.com",
            "networkMode": "auto"
        })
    );
    let patch: HubNetworkPatch = serde_json::from_value(json!({ "relayUrl": "" }))?;
    assert_eq!(patch.network_mode, None);
    assert_eq!(patch.relay_url, Some(Some(String::new())));
    let clear_patch: HubNetworkPatch = serde_json::from_value(json!({ "relayUrl": null }))?;
    assert_eq!(clear_patch.relay_url, Some(None));
    let keep_patch: HubNetworkPatch = serde_json::from_value(json!({}))?;
    assert_eq!(keep_patch.relay_url, None);

    let connected = ConnectionState::Connected {
        server: Box::new(ServerInfo {
            node_id: "hub-1".into(),
            name: "Mac".into(),
            version: "0.6.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/s.log".into(),
        }),
        link: None,
        latest_seq: 42,
        latency_ms: Some(12),
        via: ConnectionVia::Lan,
        conn_gen: 3,
        lan_urls: vec!["ws://192.168.1.2:39771/ws".into()],
    };
    let val = serde_json::to_value(&connected)?;
    assert_eq!(val["state"], "connected");
    assert_eq!(val["latestSeq"], 42);
    assert_eq!(val["latencyMs"], 12);
    assert_eq!(val["via"], "lan");
    assert_eq!(val["connGen"], 3);
    assert_eq!(val["lanUrls"], json!(["ws://192.168.1.2:39771/ws"]));
    assert!(val["link"].is_null());
    assert_eq!(
        serde_json::to_value(ConnectionState::Disconnected { reason: None })?,
        json!({ "state": "disconnected", "reason": null })
    );
    assert_eq!(
        serde_json::to_value(ConnectionState::Connecting)?,
        json!({ "state": "connecting" })
    );
    assert_eq!(
        serde_json::to_value(ConnectionState::Reconnecting { attempt: 3 })?,
        json!({ "state": "reconnecting", "attempt": 3 })
    );
    Ok(())
}

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct TempHubEnv {
    _dir: TempDir,
    pub(super) store: Arc<FileHubStore>,
    pub(super) pool: Arc<HubPool>,
}

impl TempHubEnv {
    pub(super) fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mesh-connector-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let store = Arc::new(FileHubStore::in_app_dir(&dir));
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
        Self {
            _dir: TempDir(dir),
            store,
            pool,
        }
    }

    pub(super) fn dir(&self) -> &std::path::Path {
        &self._dir.0
    }

    pub(super) fn save_hub(&self, id: &str, name: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.store.save(&HubConfig {
            hub_id: id.into(),
            name: name.into(),
            lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
            relay_url: None,
            hub_pub_key: Some("pk-1".into()),
            token: Some("tok-1".into()),
            network_mode: NetworkMode::Auto,
        })?;
        Ok(())
    }

    pub(super) async fn close_and_join(
        self,
        task: tokio::task::JoinHandle<()>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Self { _dir, store, pool } = self;
        drop(pool);
        tokio::time::timeout(Duration::from_secs(2), task).await??;
        drop(store);
        Ok(())
    }
}

pub(super) fn connected_state(
    id: &str,
    name: &str,
    latest_seq: u64,
    latency_ms: u64,
) -> ConnectionState {
    ConnectionState::Connected {
        server: Box::new(ServerInfo {
            node_id: id.into(),
            name: name.into(),
            version: "0.7.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/s.log".into(),
        }),
        link: None,
        latest_seq,
        latency_ms: Some(latency_ms),
        via: ConnectionVia::Lan,
        conn_gen: 1,
        lan_urls: Vec::new(),
    }
}

pub(super) async fn spawn_forwarder(
    env: &TempHubEnv,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<BridgeEventDto>,
    tokio::task::JoinHandle<()>,
) {
    let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel();
    let pool = Arc::clone(&env.pool);
    let store = Arc::clone(&env.store);
    let task = tokio::spawn(async move {
        run_event_forwarder(pool, store, move |ev| {
            let _ = out_tx.send(ev);
        })
        .await;
    });
    tokio::task::yield_now().await;
    (out_rx, task)
}

#[tokio::test]
async fn run_event_forwarder_syncs_changed_hub_name_to_store()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("name-sync-test");
    env.save_hub("h1", "旧名称")?;
    let _slot = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "新名称", 1, 1));
    let (mut out_rx, task) = spawn_forwarder(&env).await;
    env.pool
        .send_test_state("h1", connected_state("h1", "新名称", 1, 1));
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("未收到连接状态事件")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if env
                .store
                .list()
                .ok()
                .and_then(|list| list.into_iter().find(|h| h.hub_id == "h1"))
                .is_some_and(|h| h.name == "新名称")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    env.close_and_join(task).await
}

#[tokio::test]
async fn hub_client_runs_store_operations_and_pin_checks_async()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("bridge-test");
    env.save_hub("h1", "Mac")?;
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));

    let hubs = client.list_hubs().await?;
    assert_eq!(hubs.len(), 1);
    assert_eq!(hubs[0].hub_id, "h1");
    assert!(env.store.has_hub("h1"));
    assert!(!env.store.has_hub("missing"));
    assert!(client.has_pinned_hub("h1", "pk-1").await?);
    assert!(!client.has_pinned_hub("h1", "pk-other").await?);

    let updated = client
        .update_hub_network(
            "h1",
            HubNetworkPatch {
                network_mode: Some(NetworkMode::LanOnly),
                relay_url: None,
            },
        )
        .await?;
    assert_eq!(updated.network_mode, NetworkMode::LanOnly);

    client.remove_hub("h1").await?;
    assert!(client.list_hubs().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn run_event_forwarder_replays_snapshots_and_vanished_hubs_after_lag()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("lag-test");
    let _ = env
        .pool
        .insert_test_slot("hub-live", connected_state("hub-live", "在线主机", 9, 2));
    let _ = env
        .pool
        .insert_test_slot("hub-gone", connected_state("hub-gone", "已删主机", 9, 2));

    let (mut out_rx, task) = spawn_forwarder(&env).await;
    // 消费初始 hub-gone 上线事件（记入 active_hubs）。
    env.pool
        .send_test_state("hub-gone", connected_state("hub-gone", "已删主机", 9, 2));
    let first = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("未收到初始状态事件")?;
    assert!(matches!(
        first,
        BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-gone"
    ));

    // 同一轮同步移槽并灌满两个溢出 Hub 的通道，仅对真实溢出的 Hub 逐个重推 StreamLagged 与快照。
    env.pool.broadcast_test_lag("hub-gone");
    env.pool.remove_test_slot("hub-gone");
    env.pool.broadcast_test_lag("hub-live");

    let mut saw_live_lag = false;
    let mut saw_gone_lag = false;
    let mut live_replayed = false;
    let mut gone_replayed = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = out_rx.recv().await {
            match ev {
                BridgeEventDto::StreamLagged {
                    hub_id: None,
                    latest_seq: None,
                } => panic!("不得广播全局 StreamLagged"),
                BridgeEventDto::StreamLagged {
                    hub_id: Some(ref id),
                    latest_seq: Some(9),
                } if id == "hub-live" => saw_live_lag = true,
                BridgeEventDto::StreamLagged {
                    hub_id: Some(ref id),
                    latest_seq: None,
                } if id == "hub-gone" => saw_gone_lag = true,
                BridgeEventDto::StateChanged {
                    hub_id,
                    connection: ConnectionState::Connected { latest_seq: 9, .. },
                } if saw_live_lag && hub_id == "hub-live" => live_replayed = true,
                BridgeEventDto::StateChanged {
                    hub_id,
                    connection: ConnectionState::Disconnected { reason: None },
                } if saw_gone_lag && hub_id == "hub-gone" => gone_replayed = true,
                _ => {}
            }
            if saw_live_lag && saw_gone_lag && live_replayed && gone_replayed {
                break;
            }
        }
    })
    .await?;
    assert!(
        saw_live_lag && saw_gone_lag,
        "滞后后必须逐 Hub 发出 StreamLagged"
    );
    assert!(
        live_replayed,
        "StreamLagged 后必须重推溢出在线 Hub 的最新快照"
    );
    assert!(
        gone_replayed,
        "StreamLagged 后必须为已消失的溢出 Hub 补发 Disconnected"
    );

    env.pool.remove_test_slot("hub-live");
    env.close_and_join(task).await
}

#[tokio::test]
async fn send_command_rename_is_not_overwritten_by_stale_forwarder_event()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_protocol::{HubSettings, ServerFrame};
    use mesh_transport::{LanListener, Listener, NoiseKeypair};

    let env = TempHubEnv::new("rename-order-test");
    let keys = Arc::new(NoiseKeypair::generate()?);
    let key_b64 = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await?;
    let ws_url = format!("ws://{}", listener.local_addr());
    let hub_cfg = HubConfig {
        hub_id: "h1".into(),
        name: "初始名".into(),
        lan_urls: vec![ws_url],
        relay_url: None,
        hub_pub_key: Some(key_b64),
        token: Some("tok-1".into()),
        network_mode: NetworkMode::LanOnly,
    };
    env.store.save(&hub_cfg)?;

    let server_task = tokio::spawn(async move {
        let Ok(ch) = listener.accept().await else {
            return;
        };
        let Ok(Some(_)) = ch.recv().await else {
            return;
        };
        let welcome = ServerFrame::Welcome {
            protocol_version: mesh_protocol::PROTOCOL_VERSION,
            server: ServerInfo {
                node_id: "h1".into(),
                name: "旧名称".into(),
                version: "0.7.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            },
            latest_seq: 1,
            link: None,
            lan_addrs: Vec::new(),
        };
        let _ = ch.send(serde_json::to_vec(&welcome).unwrap()).await;
        while let Ok(Some(bytes)) = ch.recv().await {
            let Ok(frame) = serde_json::from_slice::<mesh_protocol::ClientFrame>(&bytes) else {
                break;
            };
            match frame {
                mesh_protocol::ClientFrame::Heartbeat { ts } => {
                    let ack = ServerFrame::HeartbeatAck {
                        ts,
                        lan_addrs: Vec::new(),
                    };
                    let _ = ch.send(serde_json::to_vec(&ack).unwrap()).await;
                }
                mesh_protocol::ClientFrame::Request { id, .. } => {
                    let resp = ServerFrame::Response {
                        id,
                        result: mesh_protocol::RpcResult::Ok(Box::new(Reply::HubSettings(
                            HubSettings {
                                name: "最新名称".into(),
                                idle_minutes: 30,
                                delegated_models: Default::default(),
                                max_running_children: mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN,
                                relay_url: None,
                                auto_compact: Default::default(),
                                claude_cache_ttl: Default::default(),
                                browser_mcp_enabled: true,
                                model_prefs: Default::default(),
                            },
                        ))),
                    };
                    let _ = ch.send(serde_json::to_vec(&resp).unwrap()).await;
                }
                mesh_protocol::ClientFrame::Hello { .. }
                | mesh_protocol::ClientFrame::PairingSaved { .. } => {}
            }
        }
    });

    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    // 先启动转发器，再连接并立刻通过 send_command 改名，验证旧 Welcome 状态帧绝不覆盖新名称。
    let (mut out_rx, forwarder) = spawn_forwarder(&env).await;
    client.connect("h1").await?;
    let reply = client.send_command("h1", Command::GetHubSettings).await?;
    assert!(matches!(reply, Reply::HubSettings(ref s) if s.name == "最新名称"));

    // 消费完事件流并再次注入旧名称 StateChanged（模拟滞后旧帧），存储名称必须保持「最新名称」。
    env.pool
        .send_test_state("h1", connected_state("h1", "旧名称", 1, 1));
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = out_rx.recv().await {
            if matches!(
                ev,
                BridgeEventDto::StateChanged {
                    connection: ConnectionState::Connected {
                        latency_ms: Some(1),
                        ..
                    },
                    ..
                }
            ) {
                break;
            }
        }
    })
    .await?;
    tokio::task::yield_now().await;
    assert_eq!(env.store.list()?[0].name, "最新名称");

    client.disconnect("h1").await?;
    drop(client);
    server_task.abort();
    env.close_and_join(forwarder).await
}

#[tokio::test]
async fn pair_hub_stops_stale_non_connected_slot_before_saving()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_protocol::{ClientFrame, RpcResult, ServerFrame};
    use mesh_transport::{LanListener, Listener, NoiseKeypair, PairingPayload};

    let env = TempHubEnv::new("pair-stop-stale");
    let keys = Arc::new(NoiseKeypair::generate()?);
    let key_b64 = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await?;
    let addr = listener.local_addr().to_string();

    // 先预插一个同 hub_id 的非 Connected 旧槽位（模拟旧凭证重连中）。
    let (_stale_rx, state_tx) = env
        .pool
        .insert_test_slot_with_state("h-pair", ConnectionState::Reconnecting { attempt: 3 });

    let code = PairingPayload {
        version: 1,
        node_id: "h-pair".into(),
        name: "重配主机".into(),
        hub_pub_key: key_b64,
        lan_addrs: vec![addr],
        relay_url: None,
        secret: "sec".into(),
        expires_at: i64::MAX,
    }
    .encode()?;

    let server_task = tokio::spawn(async move {
        let Ok(ch) = listener.accept().await else {
            return;
        };
        let Ok(Some(_)) = ch.recv().await else {
            return;
        };
        let welcome = ServerFrame::Welcome {
            protocol_version: mesh_protocol::PROTOCOL_VERSION,
            server: ServerInfo {
                node_id: "h-pair".into(),
                name: "重配主机".into(),
                version: "0.7.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            },
            latest_seq: 0,
            link: None,
            lan_addrs: Vec::new(),
        };
        let _ = ch.send(serde_json::to_vec(&welcome).unwrap()).await;
        if let Ok(Some(bytes)) = ch.recv().await
            && let Ok(ClientFrame::Request { id, .. }) = serde_json::from_slice(&bytes)
        {
            state_tx.send_replace((connected_state("h-pair", "旧连接", 0, 1), 1));
            let resp = ServerFrame::Response {
                id,
                result: RpcResult::Ok(Box::new(Reply::Paired {
                    token: "fresh-tok".into(),
                })),
            };
            let _ = ch.send(serde_json::to_vec(&resp).unwrap()).await;
        }
    });

    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    let entry = client
        .pair_hub(&code, Some("我的 Mac"), || "fallback".into())
        .await?;
    assert_eq!(entry.hub_id, "h-pair");
    assert!(
        env.pool.state("h-pair").await.is_none(),
        "重配落盘前必须停掉同 hub_id 非 Connected 旧槽位"
    );
    assert_eq!(env.store.list()?[0].token.as_deref(), Some("fresh-tok"));

    let _ = server_task.await;
    Ok(())
}
