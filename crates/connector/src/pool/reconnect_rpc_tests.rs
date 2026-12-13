//! 断线时拒绝新命令；未发送的旧命令不能转交给下一条连接。

use super::*;
use crate::traits::NetworkMode;
use std::sync::atomic::AtomicU32;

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
