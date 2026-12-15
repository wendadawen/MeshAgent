//! 断线时拒绝新命令；未发送的旧命令不能转交给下一条连接。

use super::*;
use crate::traits::NetworkMode;
use std::sync::atomic::AtomicU32;
use tokio::sync::Notify;

fn welcome() -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: "hub-reconn".into(),
            ..server_info()
        },
        latest_seq: 1,
        link: None,
    }
}

async fn wait_event(rx: &mut broadcast::Receiver<HubEvent>, pred: impl Fn(&HubEvent) -> bool) {
    timeout(Duration::from_secs(2), async {
        while !pred(&next_event(rx).await) {}
    })
    .await
    .expect("等待连接状态超时");
}

#[tokio::test]
async fn reconnecting_rejects_send_command_and_blocks_stale_epoch_replay() {
    let kp = Arc::new(NoiseKeypair::generate().expect("kp"));
    let hub_pub = kp.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", kp).await.expect("监听");
    let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
    let url = format!("ws://{}", listener.local_addr());

    let (drop_first_tx, drop_first_rx) = watch::channel(false);
    let (second_arrived_tx, second_arrived_rx) = oneshot::channel::<()>();
    let allow_second = Arc::new(Notify::new());
    let allow_second_srv = Arc::clone(&allow_second);
    let second_got_cmd = Arc::new(AtomicU32::new(0));
    let second_got_cmd_srv = Arc::clone(&second_got_cmd);

    tokio::spawn(async move {
        let mut generation = 0u32;
        let mut first_stop = Some(drop_first_rx);
        let mut arrived = Some(second_arrived_tx);
        while let Ok(ch) = listener.accept().await {
            generation += 1;
            let stop_rx = if generation == 1 {
                first_stop.take()
            } else {
                None
            };
            let second_tx = if generation == 2 {
                arrived.take()
            } else {
                None
            };
            let allow = Arc::clone(&allow_second_srv);
            let cmd_cnt = Arc::clone(&second_got_cmd_srv);
            tokio::spawn(async move {
                if let Some(tx) = second_tx {
                    let _ = tx.send(());
                    allow.notified().await;
                }
                let _ = read_frame(ch.as_ref()).await;
                write_frame(ch.as_ref(), &welcome()).await;
                if let Some(mut stop) = stop_rx {
                    let _ = stop.wait_for(|v| *v).await;
                    let _ = ch.close().await;
                    return;
                }
                while let Ok(Some(bytes)) = ch.recv().await {
                    match serde_json::from_slice::<ClientFrame>(&bytes).expect("解码") {
                        ClientFrame::Heartbeat { ts } => {
                            write_frame(ch.as_ref(), &ServerFrame::HeartbeatAck { ts }).await;
                        }
                        ClientFrame::Request { id, .. } => {
                            cmd_cnt.fetch_add(1, Ordering::SeqCst);
                            let resp = ServerFrame::Response {
                                id,
                                result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
                            };
                            write_frame(ch.as_ref(), &resp).await;
                        }
                        ClientFrame::Hello { .. } => {}
                    }
                }
            });
        }
    });

    let pool = Arc::new(HubPool::with_timing(
        dialer,
        ConnTiming {
            heartbeat_interval: Duration::from_secs(5),
            heartbeat_timeout: Duration::from_secs(5),
            ..fast_timing()
        },
    ));
    let mut events = pool.subscribe();
    pool.connect(HubConfig {
        hub_id: "hub-reconn".into(),
        name: "主机".into(),
        lan_urls: vec![url],
        relay_url: None,
        hub_pub_key: Some(hub_pub),
        token: Some("tok".into()),
        network_mode: NetworkMode::LanOnly,
    })
    .await
    .expect("连接");
    wait_event(&mut events, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;

    let (rpc_tx, old_epoch) = {
        let hubs = lock(&pool.hubs);
        let slot = hubs.get("hub-reconn").expect("槽位");
        (slot.rpc_tx.clone(), slot.state_rx.borrow().1)
    };
    assert!(old_epoch > 0);

    drop_first_tx.send(true).expect("触发断线");
    wait_event(&mut events, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Reconnecting { .. },
                ..
            }
        )
    })
    .await;

    // 1. 断线重连期间调用 send_command 必须立即失败，绝不挂起等待重连后自动补发。
    let err = timeout(
        Duration::from_millis(200),
        pool.send_command("hub-reconn", Command::ListLinks),
    )
    .await
    .expect("Reconnecting 期间 send_command 必须立即失败")
    .expect_err("必须返回断线错误");
    assert!(matches!(err, ConnectorError::Disconnected(_)));

    // 2. 新连接进入握手挂起窗口时，注入旧纪元滞留 RPC，验证重连成功后绝不幽灵执行。
    timeout(Duration::from_secs(2), second_arrived_rx)
        .await
        .expect("等待二次拨号到达")
        .expect("到达信号");
    let (stale_tx, stale_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch: old_epoch,
            command: Command::ListLinks,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            reply_tx: stale_tx,
        })
        .await
        .expect("入队旧纪元 RPC");

    allow_second.notify_one();
    wait_event(&mut events, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;
    let stale_res = timeout(Duration::from_secs(1), stale_rx)
        .await
        .expect("旧纪元 RPC 应立即失败")
        .expect("回执通道")
        .expect_err("旧纪元 RPC 绝不能被新连接执行");
    assert!(matches!(stale_res, ConnectorError::Disconnected(_)));
    assert_eq!(second_got_cmd.load(Ordering::SeqCst), 0);

    // 3. 恢复连接后用户手动重发可正常成功。
    let links = pool
        .send_command("hub-reconn", Command::ListLinks)
        .await
        .expect("重连后手动发送");
    assert_eq!(links, Reply::Links { links: vec![] });
    assert_eq!(second_got_cmd.load(Ordering::SeqCst), 1);
    pool.disconnect("hub-reconn").await.expect("收尾断开");
}

async fn local_hub() -> (LanListener, HubConfig) {
    let keys = Arc::new(NoiseKeypair::generate().expect("生成密钥"));
    let key = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await.expect("监听");
    let config = HubConfig {
        hub_id: "hub-reconn".into(),
        name: "主机".into(),
        lan_urls: vec![format!("ws://{}", listener.local_addr())],
        relay_url: None,
        hub_pub_key: Some(key),
        token: Some("tok".into()),
        network_mode: NetworkMode::LanOnly,
    };
    (listener, config)
}

async fn accept_hello(listener: &LanListener) -> Box<dyn Channel> {
    let ch = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("等待重连超时")
        .expect("接入");
    assert!(matches!(
        read_frame(ch.as_ref()).await,
        ClientFrame::Hello { .. }
    ));
    ch
}

#[tokio::test]
async fn transient_handshake_rejections_back_off_until_welcome() {
    let (listener, config) = local_hub().await;
    let pool = HubPool::with_timing(Arc::new(MeshDialer), fast_timing());
    let mut events = pool.subscribe();
    pool.connect(config).await.expect("连接");
    for (index, code) in [
        ErrorCode::Storage,
        ErrorCode::SessionBusy,
        ErrorCode::Timeout,
        ErrorCode::Transport,
    ]
    .into_iter()
    .enumerate()
    {
        let ch = accept_hello(&listener).await;
        write_frame(ch.as_ref(), &ServerFrame::Rejected { error: code.into() }).await;
        wait_event(&mut events, |event| {
            matches!(event, HubEvent::StateChanged {
                state: ConnectionState::Reconnecting { attempt }, ..
            } if *attempt as usize == index + 1)
        })
        .await;
    }
    let ch = accept_hello(&listener).await;
    write_frame(ch.as_ref(), &welcome()).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;
    pool.disconnect("hub-reconn").await.expect("断开");
}

#[tokio::test]
async fn explicit_disconnect_and_removal_publish_final_state_but_replacement_does_not() {
    use crate::{FileHubStore, HubClient};

    let (listener, mut config) = local_hub().await;
    let dir = std::env::temp_dir().join(format!("mesh-stop-hub-{}", std::process::id()));
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    store.save(&config).expect("保存主机");
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let client = HubClient::new(Arc::clone(&pool), store);
    let mut events = pool.subscribe();
    let id = config.hub_id.clone();
    for remove in [false, true] {
        client.connect(&id).await.expect("启动连接");
        let first = accept_hello(&listener).await;
        write_frame(first.as_ref(), &welcome()).await;
        wait_event(&mut events, |event| {
            matches!(
                event,
                HubEvent::StateChanged {
                    state: ConnectionState::Connected { .. },
                    ..
                }
            )
        })
        .await;

        // 不向前端暴露旧代际退出时的断开状态。
        config.token = Some("新凭证".into());
        pool.connect(config.clone()).await.expect("替换槽位");
        let second = accept_hello(&listener).await;
        write_frame(second.as_ref(), &welcome()).await;
        wait_event(&mut events, |event| {
            assert!(!matches!(
                event,
                HubEvent::StateChanged {
                    state: ConnectionState::Disconnected { .. },
                    ..
                }
            ));
            matches!(
                event,
                HubEvent::StateChanged {
                    state: ConnectionState::Connected { .. },
                    ..
                }
            )
        })
        .await;

        if remove {
            client.remove_hub(&id).await.expect("移除主机");
        } else {
            client.disconnect(&id).await.expect("主动断开");
        }
        assert!(matches!(events.try_recv(), Ok(HubEvent::StateChanged {
            hub_id, state: ConnectionState::Disconnected { reason: None }
        }) if hub_id == id));
        assert!(events.is_empty(), "终态只能发布一次");
        assert!(pool.state(&id).await.is_none());
    }
    assert!(client.list_hubs().await.expect("主机列表").is_empty());
    std::fs::remove_dir_all(dir).expect("清理测试目录");
}

#[tokio::test]
async fn client_serializes_removal_and_network_replacement_with_connect() {
    use crate::{FileHubStore, HubClient, HubNetworkPatch};

    let (_listener, config) = local_hub().await;
    let id = &config.hub_id;
    let dir = std::env::temp_dir().join(format!("mesh-lifecycle-{}", std::process::id()));
    let store = Arc::new(FileHubStore::in_app_dir(&dir));
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let client = HubClient::new(Arc::clone(&pool), Arc::clone(&store));
    store.save(&config).expect("保存配置");
    timeout(Duration::from_secs(5), async {
        client.connect(id).await.expect("注册连接");
        let generation = lock(&pool.active_gens)[id];
        store.sync_hub_name(id, "改名").expect("保存新名称");
        client.connect(id).await.expect("改名后探活");
        assert_eq!(lock(&pool.active_gens)[id], generation);

        let patch = HubNetworkPatch {
            network_mode: Some(NetworkMode::Auto),
            relay_url: None,
        };
        let (changed, connected) =
            tokio::join!(client.update_hub_network(id, patch), client.connect(id));
        changed.expect("更新网络");
        connected.expect("新配置连接");
        assert_eq!(lock(&pool.hubs)[id].config.network_mode, NetworkMode::Auto);
        assert_ne!(lock(&pool.active_gens)[id], generation);

        // 先把移除和迟到的连接排在同一个门闩后，再依序放行，连接必须重读已删除的配置。
        let guard = pool.lock_hub(id).await;
        let (removed, late, ()) =
            tokio::join!(biased; client.remove_hub(id), client.connect(id), async { drop(guard) });
        removed.expect("移除主机");
        assert_eq!(late.expect_err("不得复活").code, ErrorCode::HubNotFound);
        assert!(!store.has_hub(id));
        assert!(pool.state(id).await.is_none());
    })
    .await
    .expect("生命周期操作死锁");
    std::fs::remove_dir_all(dir).expect("清理测试目录");
}

#[tokio::test]
async fn stale_wake_during_handshake_does_not_trigger_probe_on_steady_entry() {
    let (listener, config) = local_hub().await;
    let pool = HubPool::with_timing(
        Arc::new(MeshDialer),
        ConnTiming {
            heartbeat_interval: Duration::from_millis(40),
            heartbeat_timeout: Duration::from_secs(5),
            rewake_debounce: Duration::from_secs(5),
            ..fast_timing()
        },
    );
    let mut events = pool.subscribe();
    pool.connect(config.clone()).await.expect("启动连接");

    // 第一次握手期间发 wake：立即中止第一次连接并进入 5s rewake 防抖窗口。
    let _first = accept_hello(&listener).await;
    pool.connect(config.clone()).await.expect("首次切网重拨");

    // 第二次握手期间再次发 wake（落在防抖窗口内，不会打断握手，但会留下未消费的新代际号）。
    let second = accept_hello(&listener).await;
    pool.connect(config.clone()).await.expect("握手期残留唤醒");
    write_frame(second.as_ref(), &welcome()).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;

    // 建连后客户端发首条常规心跳；服务端只回普通 Event 不回 HeartbeatAck：
    // 若陈旧 wake 已排空，客户端处于 Beat::WaitAck 会被 Event 重置为 Idle 并在 40ms 后发出第 2 条心跳；
    // 若误入 Beat::Probe，则普通 Event 无法解除 Probe，绝不会再发第 2 条心跳。
    assert!(matches!(
        read_frame(second.as_ref()).await,
        ClientFrame::Heartbeat { .. }
    ));
    write_frame(
        second.as_ref(),
        &ServerFrame::Event {
            envelope: envelope(2),
        },
    )
    .await;
    assert!(matches!(
        read_frame(second.as_ref()).await,
        ClientFrame::Heartbeat { .. }
    ));
    pool.disconnect("hub-reconn").await.expect("断开");
}

#[tokio::test]
async fn rapid_post_welcome_drop_keeps_backoff_until_min_healthy_duration() {
    let (listener, config) = local_hub().await;
    let pool = HubPool::with_timing(
        Arc::new(MeshDialer),
        ConnTiming {
            heartbeat_interval: Duration::from_millis(35),
            heartbeat_timeout: Duration::from_secs(2),
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(200),
            min_healthy_duration: Duration::from_millis(55),
            ..fast_timing()
        },
    );
    let mut events = pool.subscribe();
    pool.connect(config).await.expect("启动连接");

    // 前两次握手拿到 Welcome 后秒断（存活远小于 55ms），attempt 必须递增而非被 Welcome 清零。
    for expected_attempt in [1u32, 2u32] {
        let ch = accept_hello(&listener).await;
        write_frame(ch.as_ref(), &welcome()).await;
        let _ = ch.close().await;
        wait_event(&mut events, |event| {
            matches!(
                event,
                HubEvent::StateChanged {
                    state: ConnectionState::Reconnecting { attempt },
                    ..
                } if *attempt == expected_attempt
            )
        })
        .await;
    }

    // 第 3 次稳定存活：连续完成 3 轮心跳（t=0, 35ms, 70ms > 55ms）后再断开，退避计数应复位为 1。
    let ch = accept_hello(&listener).await;
    write_frame(ch.as_ref(), &welcome()).await;
    for _ in 0..3 {
        let ClientFrame::Heartbeat { ts } = read_frame(ch.as_ref()).await else {
            panic!("预期稳态心跳");
        };
        write_frame(ch.as_ref(), &ServerFrame::HeartbeatAck { ts }).await;
    }
    let _ = ch.close().await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            HubEvent::StateChanged {
                state: ConnectionState::Reconnecting { attempt: 1 },
                ..
            }
        )
    })
    .await;
    pool.disconnect("hub-reconn").await.expect("断开");
}

#[tokio::test]
async fn open_channel_and_handshake_abort_immediately_on_network_wake() {
    use mesh_transport::{Endpoint, TransportError};

    struct StallingFirstDialer {
        calls: AtomicU32,
        first_started: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Dialer for StallingFirstDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                self.first_started.notify_one();
                std::future::pending::<()>().await;
            }
            MeshDialer.connect(endpoint).await
        }
    }

    let (listener, config) = local_hub().await;
    let first_started = Arc::new(Notify::new());
    let dialer = Arc::new(StallingFirstDialer {
        calls: AtomicU32::new(0),
        first_started: Arc::clone(&first_started),
    });
    let pool = HubPool::with_timing(
        dialer,
        ConnTiming {
            handshake_timeout: Duration::from_secs(10),
            rewake_debounce: Duration::ZERO,
            ..fast_timing()
        },
    );
    let mut events = pool.subscribe();
    pool.connect(config.clone()).await.expect("启动连接");

    // 1. open_channel 阻塞在旧网卡上时，切网唤醒必须立刻中止并重拨（远早于 10s 握手超时）。
    timeout(Duration::from_secs(1), first_started.notified())
        .await
        .expect("等待首次拨号进入阻塞");
    pool.connect(config.clone()).await.expect("拨号期切网唤醒");

    // 2. 第 2 次拨号连上后故意卡在 handshake 不发 Welcome，再次切网唤醒应立刻中止旧握手重拨。
    let stalled_handshake = accept_hello(&listener).await;
    pool.connect(config).await.expect("握手期切网唤醒");
    let third = accept_hello(&listener).await;
    drop(stalled_handshake);
    write_frame(third.as_ref(), &welcome()).await;
    wait_event(&mut events, |event| {
        matches!(
            event,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;
    pool.disconnect("hub-reconn").await.expect("断开");
}
