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
        serde_json::to_value(BridgeEventDto::StreamLagged { hub_id: None })?,
        json!({ "kind": "stream_lagged" })
    );
    assert_eq!(
        serde_json::to_value(BridgeEventDto::StreamLagged {
            hub_id: Some("hub-1".into())
        })?,
        json!({ "kind": "stream_lagged", "hubId": "hub-1" })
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
    assert_eq!(patch.relay_url.as_deref(), Some(""));

    let connected = ConnectionState::Connected {
        server: ServerInfo {
            node_id: "hub-1".into(),
            name: "Mac".into(),
            version: "0.6.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/s.log".into(),
        },
        link: None,
        latest_seq: 42,
        latency_ms: Some(12),
        via: ConnectionVia::Lan,
    };
    let val = serde_json::to_value(&connected)?;
    assert_eq!(val["state"], "connected");
    assert_eq!(val["latestSeq"], 42);
    assert_eq!(val["latencyMs"], 12);
    assert_eq!(val["via"], "lan");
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

#[tokio::test]
async fn run_event_forwarder_syncs_changed_hub_name_to_store()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::sync::mpsc;

    let dir = std::env::temp_dir().join(format!(
        "mesh-connector-name-sync-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    store.save(&HubConfig {
        hub_id: "h1".into(),
        name: "旧名称".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: None,
        hub_pub_key: Some("pk-1".into()),
        token: Some("tok-1".into()),
        network_mode: NetworkMode::Auto,
    })?;
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let forward_pool = Arc::clone(&pool);
    let forward_store = Arc::clone(&store);
    let task = tokio::spawn(async move {
        run_event_forwarder(forward_pool, forward_store, move |ev| {
            let _ = out_tx.send(ev);
        })
        .await;
    });
    tokio::task::yield_now().await;
    pool.send_test_state(
        "h1",
        ConnectionState::Connected {
            server: ServerInfo {
                node_id: "h1".into(),
                name: "新名称".into(),
                version: "0.7.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            },
            link: None,
            latest_seq: 1,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
        },
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("未收到连接状态事件")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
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
    drop(pool);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn hub_client_runs_store_operations_and_pin_checks_async()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!(
        "mesh-connector-bridge-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    store.save(&HubConfig {
        hub_id: "h1".into(),
        name: "Mac".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: None,
        hub_pub_key: Some("pk-1".into()),
        token: Some("tok-1".into()),
        network_mode: NetworkMode::Auto,
    })?;
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let client = HubClient::new(pool, Arc::clone(&store));

    let hubs = client.list_hubs().await?;
    assert_eq!(hubs.len(), 1);
    assert_eq!(hubs[0].hub_id, "h1");
    assert!(store.has_hub("h1"));
    assert!(!store.has_hub("missing"));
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
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn run_event_forwarder_replays_snapshots_and_vanished_hubs_after_lag()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::sync::mpsc;

    let dir = std::env::temp_dir().join(format!(
        "mesh-connector-lag-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let connected = |id: &str, name: &str| ConnectionState::Connected {
        server: ServerInfo {
            node_id: id.into(),
            name: name.into(),
            version: "0.7.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/s.log".into(),
        },
        link: None,
        latest_seq: 9,
        latency_ms: Some(2),
        via: ConnectionVia::Lan,
    };
    pool.set_test_slot_state("hub-live", connected("hub-live", "在线主机"));
    pool.set_test_slot_state("hub-gone", connected("hub-gone", "已删主机"));

    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let forward_pool = Arc::clone(&pool);
    let forward_store = Arc::clone(&store);
    let task = tokio::spawn(async move {
        run_event_forwarder(forward_pool, forward_store, move |ev| {
            let _ = out_tx.send(ev);
        })
        .await;
    });

    // 让 forwarder 订阅就绪并消费初始 hub-gone 上线事件（记入 active_hubs）。
    tokio::task::yield_now().await;
    pool.send_test_state("hub-gone", connected("hub-gone", "已删主机"));
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("未收到初始状态事件")?;
    assert!(matches!(
        first,
        BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-gone"
    ));

    // 同一轮同步移槽并灌满广播通道，必然让 forwarder 收到真实 RecvError::Lagged。
    pool.remove_test_slot("hub-gone");
    pool.broadcast_test_lag("hub-live");

    let mut saw_lag = false;
    let mut live_replayed = false;
    let mut gone_replayed = false;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(ev) = out_rx.recv().await {
            match ev {
                BridgeEventDto::StreamLagged { hub_id: None } => saw_lag = true,
                BridgeEventDto::StateChanged {
                    hub_id,
                    connection: ConnectionState::Connected { latest_seq: 9, .. },
                } if saw_lag && hub_id == "hub-live" => live_replayed = true,
                BridgeEventDto::StateChanged {
                    hub_id,
                    connection: ConnectionState::Disconnected { reason: None },
                } if saw_lag && hub_id == "hub-gone" => gone_replayed = true,
                _ => {}
            }
            if saw_lag && live_replayed && gone_replayed {
                break;
            }
        }
    })
    .await?;
    assert!(saw_lag, "滞后后必须发出 StreamLagged");
    assert!(live_replayed, "StreamLagged 后必须重推在线 Hub 的最新快照");
    assert!(
        gone_replayed,
        "StreamLagged 后必须为已消失 Hub 补发 Disconnected"
    );

    pool.remove_test_slot("hub-live");
    drop(pool);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
