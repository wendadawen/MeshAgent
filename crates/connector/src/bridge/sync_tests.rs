//! Hub 名称修订号安全边界与 `slot_gen` 代际隔离回归测试。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Command, Event, HubSettings, Reply};

use super::tests::{TempHubEnv, connected_state, spawn_forwarder};
use super::{BridgeEventDto, HubClient};
use crate::traits::ConnectionState;

#[tokio::test]
async fn removed_slot_without_latest_hub_name_never_mints_rev_or_overwrites_store()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("no-mint-rev");
    env.save_hub("h1", "重配后的新名")?;

    // 插入测试槽位（状态为 Connected），再在收到 RPC 后移除槽位清空 hub_names，模拟并发删槽。
    let mut rpc_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "旧连接名", 1, 1));
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    let pool_for_reply = Arc::clone(&env.pool);
    let reply_task = tokio::spawn(async move {
        let rpc = rpc_rx.recv().await.expect("应收到 GetHubSettings");
        // 先移除槽位使 latest_hub_name 返回 None，再返回滞后的旧名称设置。
        pool_for_reply.remove_test_slot("h1");
        let _ = rpc.reply_tx.send(Ok(Reply::HubSettings(HubSettings {
            name: "已移除槽位的旧名".into(),
            idle_minutes: 30,
            delegated_models: Default::default(),
            max_running_children: mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN,
            relay_url: None,
            auto_compact: Default::default(),
            claude_cache_ttl: Default::default(),
            browser_mcp_enabled: true,
            model_prefs: Default::default(),
        })));
    });

    let reply = client.send_command("h1", Command::GetHubSettings).await?;
    assert!(matches!(reply, Reply::HubSettings(_)));
    reply_task.await?;

    // latest_hub_name 为 None 时必须跳过落盘，绝不铸造新修订号覆写重配名称。
    assert_eq!(env.store.list()?[0].name, "重配后的新名");
    Ok(())
}

#[tokio::test]
async fn forwarder_filters_stale_slot_gen_events_after_remove_and_immediate_repair()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("slot-gen-bridge");
    env.save_hub("h1", "新配对主机")?;
    let _old_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "旧主机", 5, 1));
    let old_gen = env.pool.active_slot_gen("h1").expect("旧槽位代际");

    let (mut out_rx, task) = spawn_forwarder(&env).await;

    // 模拟删除 h1 后立即以同 hub_id 重配新槽位，期间旧代际滞留的各类帧仍在广播通道中。
    env.pool.remove_test_slot("h1");
    let _new_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "新配对主机", 1, 1));
    let new_gen = env.pool.active_slot_gen("h1").expect("新槽位代际");
    assert_ne!(old_gen, new_gen);

    env.pool.send_test_envelope_with_gen(
        "h1",
        old_gen,
        6,
        Some("s-old"),
        Event::TextDelta {
            text: "旧连接泄漏".into(),
        },
    );
    env.pool.send_test_state_with_gen(
        "h1",
        old_gen,
        ConnectionState::Disconnected { reason: None },
    );
    env.pool
        .send_test_state_with_gen("h1", old_gen, connected_state("h1", "旧主机", 9, 1));

    // 仅新代际的事件应被转发。
    env.pool
        .send_test_state_with_gen("h1", new_gen, connected_state("h1", "新配对主机", 1, 1));
    env.pool.send_test_envelope_with_gen(
        "h1",
        new_gen,
        2,
        Some("s-new"),
        Event::TextDelta {
            text: "新连接正常".into(),
        },
    );

    let first = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到新代际 StateChanged")?;
    assert!(matches!(
        first,
        BridgeEventDto::StateChanged {
            ref hub_id,
            connection: ConnectionState::Connected { latest_seq: 1, .. },
        } if hub_id == "h1"
    ));
    let second = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到新代际 Envelope")?;
    assert!(matches!(
        second,
        BridgeEventDto::EnvelopeBatch { ref hub_id, ref envelopes }
            if hub_id == "h1"
                && envelopes.len() == 1
                && envelopes[0].seq == 2
                && envelopes[0].session_id.as_deref() == Some("s-new")
    ));
    assert!(out_rx.try_recv().is_err(), "旧代际滞留帧必须全部丢弃");
    assert_eq!(env.store.list()?[0].name, "新配对主机");

    env.pool.remove_test_slot("h1");
    env.close_and_join(task).await
}

#[tokio::test]
async fn forwarder_invalidates_synced_names_on_slot_gen_change_and_connecting()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("resync-name-on-repair");
    env.save_hub("h1", "初始名")?;
    let _old_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let (mut out_rx, task) = spawn_forwarder(&env).await;

    // 首次上线将存储同步为「工作室 Mac」。
    env.pool
        .send_test_state("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到首次状态")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while env
            .store
            .list()
            .ok()
            .and_then(|v| v.into_iter().next())
            .is_none_or(|h| h.name != "工作室 Mac")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    // 删除并立即同 hub_id 重配（落盘先写入「重配初始名」），旧 Disconnected 被 slot_gen 丢弃；
    // 新槽位连上时服务端仍是「工作室 Mac」，必须因 slot_gen 变更失效 synced_names 而重新落盘同步。
    env.pool.remove_test_slot("h1");
    env.save_hub("h1", "重配初始名")?;
    let _new_rx = env
        .pool
        .insert_test_slot("h1", connected_state("h1", "工作室 Mac", 1, 1));
    env.pool
        .send_test_state("h1", connected_state("h1", "工作室 Mac", 1, 1));
    let _ = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("应收到重配上线状态")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while env
            .store
            .list()
            .ok()
            .and_then(|v| v.into_iter().next())
            .is_none_or(|h| h.name != "工作室 Mac")
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(env.store.list()?[0].name, "工作室 Mac");

    env.pool.remove_test_slot("h1");
    env.close_and_join(task).await
}

#[tokio::test]
async fn pair_hub_preserves_relay_mode_and_merges_lan_urls()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::traits::{HubConfig, NetworkMode};
    use mesh_protocol::{ClientFrame, RpcResult, ServerFrame, ServerInfo};
    use mesh_transport::{LanListener, Listener, NoiseKeypair, PairingPayload};

    let env = TempHubEnv::new("pair-merge");
    let keys = Arc::new(NoiseKeypair::generate()?);
    let key_b64 = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await?;
    let new_addr = listener.local_addr().to_string();
    let new_url = format!("ws://{new_addr}/ws");
    env.store.save(&HubConfig {
        hub_id: "h-merge".into(),
        name: "旧主机".into(),
        lan_urls: vec!["ws://192.168.1.9:39771/ws".into()],
        relay_url: Some("wss://relay.keep.example.com".into()),
        hub_pub_key: Some(key_b64.clone()),
        token: Some("old-tok".into()),
        network_mode: NetworkMode::RelayOnly,
    })?;
    let code = PairingPayload {
        version: 1,
        node_id: "h-merge".into(),
        name: "重配主机".into(),
        hub_pub_key: key_b64,
        lan_addrs: vec![new_addr],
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
                node_id: "h-merge".into(),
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
            && let Ok(ClientFrame::Request {
                id,
                command: mesh_protocol::Command::RedeemPairingCode { link_name, .. },
            }) = serde_json::from_slice(&bytes)
        {
            assert_eq!(link_name, "机".repeat(32));
            let resp = ServerFrame::Response {
                id,
                result: RpcResult::Ok(Box::new(Reply::Paired {
                    token: "new-tok".into(),
                })),
            };
            let _ = ch.send(serde_json::to_vec(&resp).unwrap()).await;
            let ack = tokio::time::timeout(Duration::from_secs(3), ch.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<ClientFrame>(&ack).unwrap(),
                ClientFrame::PairingSaved {
                    token: "new-tok".into(),
                    previous_token: Some("old-tok".into())
                }
            );
        }
    });
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    let entry = client.pair_hub(&code, None, || "机".repeat(33)).await?;
    assert_eq!(
        entry.relay_url.as_deref(),
        Some("wss://relay.keep.example.com")
    );
    assert_eq!(entry.network_mode, NetworkMode::RelayOnly);
    assert_eq!(
        entry.lan_urls,
        vec![new_url, "ws://192.168.1.9:39771/ws".to_owned()]
    );
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn local_pair_rejects_connecting_slot_before_redeeming()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_protocol::ErrorCode;

    let env = TempHubEnv::new("persist-connecting");
    let _rx = env
        .pool
        .insert_test_slot("h-conn", ConnectionState::Connecting);
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));
    let err = client
        .pair_local_hub("本机", "h-conn", "pk", "ws://127.0.0.1:1/ws", "sec", "Mac")
        .await
        .expect_err("local_pair 落盘不得踢断 Connecting 槽位");
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(matches!(
        env.pool.state("h-conn").await,
        Some(ConnectionState::Connecting)
    ));
    env.pool.remove_test_slot("h-conn");
    Ok(())
}

#[tokio::test]
async fn forwarder_single_hub_lag_never_emits_global_lag_or_touches_healthy_hub()
-> Result<(), Box<dyn std::error::Error>> {
    let env = TempHubEnv::new("bridge-lag-iso");
    let _ = env
        .pool
        .insert_test_slot("hub-noisy", connected_state("hub-noisy", "吵闹", 50, 2));
    let _ = env
        .pool
        .insert_test_slot("hub-quiet", connected_state("hub-quiet", "健康", 5, 2));
    let (mut out_rx, task) = spawn_forwarder(&env).await;
    env.pool
        .send_test_state("hub-quiet", connected_state("hub-quiet", "健康", 5, 2));
    let init = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
        .await?
        .ok_or("初始上线事件")?;
    assert!(matches!(
        init,
        BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-quiet"
    ));

    // 先给健康 Hub 发送可靠事件，再让 hub-noisy 溢出。
    env.pool.send_test_envelope(
        "hub-quiet",
        6,
        Some("s-q"),
        Event::TextDelta {
            text: "健康事件".into(),
        },
    );
    env.pool.broadcast_test_lag("hub-noisy");

    let mut saw_noisy_lag = false;
    let mut saw_noisy_state = false;
    let mut saw_quiet_event = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = out_rx.recv().await {
            match ev {
                BridgeEventDto::StreamLagged { hub_id: None, .. } => {
                    panic!("单 Hub 溢出不得广播全局 StreamLagged")
                }
                BridgeEventDto::StreamLagged {
                    hub_id: Some(ref id),
                    ..
                } if id == "hub-quiet" => panic!("不得误给健康 Hub 发送 StreamLagged"),
                BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-quiet" => {
                    panic!("不得误给健康 Hub 重推 StateChanged 快照")
                }
                BridgeEventDto::StreamLagged {
                    hub_id: Some(ref id),
                    latest_seq: Some(50),
                } if id == "hub-noisy" => saw_noisy_lag = true,
                BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-noisy" => {
                    saw_noisy_state = true
                }
                BridgeEventDto::EnvelopeBatch {
                    ref hub_id,
                    ref envelopes,
                } if hub_id == "hub-quiet" && envelopes.iter().any(|e| e.seq == 6) => {
                    saw_quiet_event = true
                }
                _ => {}
            }
            if saw_noisy_lag && saw_noisy_state && saw_quiet_event {
                break;
            }
        }
    })
    .await?;
    assert!(saw_noisy_lag && saw_noisy_state && saw_quiet_event);
    env.pool.remove_test_slot("hub-noisy");
    env.pool.remove_test_slot("hub-quiet");
    env.close_and_join(task).await
}

#[tokio::test]
async fn cancelled_persist_paired_hub_keeps_local_pair_guard_until_save_finishes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::traits::{HubConfig, NetworkMode};
    use mesh_protocol::ErrorCode;

    let env = TempHubEnv::new("persist-cancel-guard");
    let client = HubClient::new(Arc::clone(&env.pool), Arc::clone(&env.store));

    // 先独占持有存储锁，确保 store.save 在阻塞线程内挂起直至显式放锁。
    let store_path = env.dir().join("hubs-v4.json");
    let file_lock = crate::store_fs::lock_store_exclusive(&store_path)?;

    let task = tokio::spawn({
        let client = client.clone();
        async move {
            let pair_guard = client.pool.lock_pair("h-cancel").await?;
            client
                .persist_paired_hub(
                    HubConfig {
                        hub_id: "h-cancel".into(),
                        name: "本机取消测试".into(),
                        lan_urls: vec!["ws://127.0.0.1:39771/ws".into()],
                        relay_url: None,
                        hub_pub_key: Some("pk".into()),
                        token: Some("tok".into()),
                        network_mode: NetworkMode::Auto,
                    },
                    pair_guard,
                    crate::conn::test_harness::mock_pair("cancel").0,
                )
                .await
        }
    });

    // current_thread 下 yield 一次后 task 必已穿过无让出点的 state/stop_hub_locked 并挂起在 run_store 的 JoinHandle 上。
    tokio::task::yield_now().await;
    assert!(env.pool.is_hub_locked_for_test("h-cancel"));

    // 取消调用方 Future 后，阻塞线程仍应持有配对锁直至落盘完成。
    task.abort();
    let _ = task.await;
    let err = env
        .pool
        .lock_pair("h-cancel")
        .await
        .err()
        .ok_or("取消 Future 后落盘未结束前必须仍持有配对锁")?;
    assert!(matches!(
        err,
        crate::traits::ConnectorError::Remote(ref e) if e.code == ErrorCode::RateLimited
    ));

    // 放开文件锁后，落盘完成并自动释放配对锁。
    drop(file_lock);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match env.pool.lock_pair("h-cancel").await {
                Ok(g) => break g,
                Err(_) => tokio::task::yield_now().await,
            }
        }
    })
    .await?;
    assert_eq!(env.store.list()?.len(), 1);
    assert_eq!(env.store.list()?[0].hub_id, "h-cancel");
    Ok(())
}

#[tokio::test]
async fn welcome_lan_addrs_syncs_to_store_and_triggers_immediate_relay_to_lan_switchback()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::conn::ConnTiming;
    use crate::conn::test_harness::mock_pair;
    use crate::traits::{ConnectionVia, HubConfig, NetworkMode};
    use crate::{FileHubStore, HubPool, run_event_forwarder};
    use async_trait::async_trait;
    use mesh_protocol::{ClientFrame, PROTOCOL_VERSION, ServerFrame, ServerInfo};
    use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
    use std::sync::Mutex;

    struct SwitchDialer {
        relay_ch: Mutex<Option<Box<dyn Channel>>>,
        lan_ch: Mutex<Option<Box<dyn Channel>>>,
    }
    #[async_trait]
    impl Dialer for SwitchDialer {
        async fn connect(&self, ep: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match ep {
                Endpoint::LanWs { url, .. } if url == "ws://192.168.145.43:39771/ws" => self
                    .lan_ch
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| TransportError::Connect("lan used".into())),
                Endpoint::LanWs { .. } => Err(TransportError::Connect("stale lan".into())),
                Endpoint::WssRelay { .. } => self
                    .relay_ch
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| TransportError::Connect("relay used".into())),
            }
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "mesh-lan-sync-{}-{}",
        std::process::id(),
        crate::store::next_name_rev()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    let cfg = HubConfig {
        hub_id: "h-sync".into(),
        name: "Mac".into(),
        lan_urls: vec!["ws://10.26.147.130:39771/ws".into()],
        relay_url: Some("wss://relay.invalid".into()),
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: NetworkMode::Auto,
    };
    store.save(&cfg)?;

    let (relay_ch, mut relay_peer) = mock_pair("relay");
    let (lan_ch, mut lan_peer) = mock_pair("ws://192.168.145.43:39771/ws");
    let dialer: Arc<dyn Dialer> = Arc::new(SwitchDialer {
        relay_ch: Mutex::new(Some(relay_ch)),
        lan_ch: Mutex::new(Some(lan_ch)),
    });
    let timing = ConnTiming {
        switchback_interval: Duration::from_secs(600),
        switchback_probe_timeout: Duration::from_secs(2),
        ..ConnTiming::default()
    };
    let pool = Arc::new(HubPool::with_timing(dialer, timing));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let forwarder = tokio::spawn(run_event_forwarder(
        Arc::clone(&pool),
        Arc::clone(&store),
        move |dto| {
            let _ = tx.send(dto);
        },
    ));

    pool.connect(cfg).await?;
    assert!(matches!(
        relay_peer.next_frame().await,
        ClientFrame::Hello { .. }
    ));
    let mk_welcome = |seq| ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: "h-sync".into(),
            name: "Mac".into(),
            version: "0.10.37".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: String::new(),
        },
        latest_seq: seq,
        link: None,
        lan_addrs: vec!["192.168.145.43:39771".into(), "127.0.0.1:39771".into()],
    };
    relay_peer.send(&mk_welcome(1));

    // 即使 switchback_interval=600s，收到新 lan_addrs 后也应在 ~150ms 内立刻探优并直连新 IP。
    assert!(matches!(
        lan_peer.next_frame().await,
        ClientFrame::Hello { .. }
    ));
    lan_peer.send(&mk_welcome(2));

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(BridgeEventDto::StateChanged {
                connection:
                    ConnectionState::Connected {
                        via: ConnectionVia::Lan,
                        ..
                    },
                ..
            }) = rx.recv().await
            {
                break;
            }
        }
    })
    .await?;

    // 确认新非回环局域网地址已异步持久化写入 hubs-v4.json（排在首位，旧地址保留在后，回环被过滤）。
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let list = store.list().expect("list");
            if list[0].lan_urls.first().map(String::as_str) == Some("ws://192.168.145.43:39771/ws")
            {
                assert_eq!(
                    list[0].lan_urls,
                    vec![
                        "ws://192.168.145.43:39771/ws".to_owned(),
                        "ws://10.26.147.130:39771/ws".to_owned(),
                    ]
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;

    pool.disconnect("h-sync").await?;
    drop(pool);
    let _ = tokio::time::timeout(Duration::from_secs(2), forwarder).await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
