//! Hub 连接池单元测试：握手、心跳、断线重连补齐、去重与鉴权失败停止重连。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, Event, EventEnvelope, PROTOCOL_VERSION, Reply, RpcResult,
    ServerFrame, ServerInfo,
};
use mesh_transport::{Channel, Dialer, LanListener, Listener, MeshDialer, NoiseKeypair};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use super::*;
use crate::traits::HubEvent;

#[path = "frame_tests.rs"]
mod frame_tests;

#[path = "reconnect_rpc_tests.rs"]
mod reconnect_rpc_tests;

fn fast_timing() -> ConnTiming {
    ConnTiming {
        heartbeat_interval: Duration::from_millis(30),
        heartbeat_timeout: Duration::from_millis(300),
        probe_timeout: Duration::from_millis(300),
        request_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(2),
        connect_wait: Duration::from_secs(2),
        backoff_initial: Duration::from_millis(30),
        backoff_max: Duration::from_millis(200),
        min_healthy_duration: Duration::from_millis(80),
        rewake_debounce: Duration::from_millis(20),
        ..ConnTiming::default()
    }
}

fn server_info() -> ServerInfo {
    ServerInfo {
        node_id: "node-1".into(),
        name: "dev".into(),
        version: "0.1.0".into(),
        platform: "test".into(),
        data_dir: "/tmp/.meshagent".into(),
        log_path: "/tmp/.meshagent/server.log".into(),
    }
}

fn envelope(seq: u64) -> EventEnvelope {
    EventEnvelope {
        seq,
        ts: 0,
        session_id: None,
        event: Event::TextDelta {
            text: format!("e{seq}"),
        },
    }
}

struct HelloReport {
    generation: u32,
    since_seq: Option<u64>,
    token: Option<String>,
}

async fn write_frame(channel: &dyn Channel, frame: &ServerFrame) {
    let bytes = serde_json::to_vec(frame).expect("编码服务端帧");
    channel.send(bytes).await.expect("发送服务端帧");
}

async fn read_frame(channel: &dyn Channel) -> ClientFrame {
    let bytes = timeout(Duration::from_secs(2), channel.recv())
        .await
        .expect("读帧超时")
        .expect("读帧失败")
        .expect("对端关闭");
    serde_json::from_slice(&bytes).expect("解码客户端帧")
}

async fn next_event(rx: &mut broadcast::Receiver<HubEvent>) -> HubEvent {
    loop {
        match rx.recv().await {
            Ok(event) => return event,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(err) => panic!("订阅关闭: {err}"),
        }
    }
}

async fn drive_conn(
    channel: Box<dyn Channel>,
    generation: u32,
    hello_tx: mpsc::Sender<HelloReport>,
    mut stop_rx: Option<watch::Receiver<bool>>,
    list_dirs_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
) {
    let channel: Arc<dyn Channel> = Arc::from(channel);
    let hello = read_frame(channel.as_ref()).await;
    let ClientFrame::Hello {
        protocol_version,
        token,
        since_seq,
    } = hello
    else {
        panic!("首帧应为 Hello");
    };
    assert_eq!(protocol_version, PROTOCOL_VERSION);
    hello_tx
        .send(HelloReport {
            generation,
            since_seq,
            token,
        })
        .await
        .expect("上报握手");

    let latest = if generation == 1 { 2 } else { 4 };
    write_frame(
        channel.as_ref(),
        &ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info(),
            latest_seq: latest,
            link: None,
        },
    )
    .await;
    if generation == 1 {
        write_frame(
            channel.as_ref(),
            &ServerFrame::Event {
                envelope: envelope(2),
            },
        )
        .await;
        write_frame(
            channel.as_ref(),
            &ServerFrame::Event {
                envelope: envelope(3),
            },
        )
        .await;
    } else {
        write_frame(
            channel.as_ref(),
            &ServerFrame::Event {
                envelope: envelope(3),
            },
        )
        .await;
        write_frame(
            channel.as_ref(),
            &ServerFrame::Event {
                envelope: envelope(4),
            },
        )
        .await;
    }

    loop {
        let cancelled = async {
            match stop_rx.as_mut() {
                Some(rx) => {
                    if *rx.borrow() {
                        return;
                    }
                    let _ = rx.wait_for(|flag| *flag).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = cancelled => {
                let _ = channel.close().await;
                return;
            }
            msg = channel.recv() => {
                let Ok(Some(bytes)) = msg else {
                    return;
                };
                let frame: ClientFrame = serde_json::from_slice(&bytes).expect("解码");
                match frame {
                    ClientFrame::Heartbeat { ts } => {
                        write_frame(channel.as_ref(), &ServerFrame::HeartbeatAck { ts }).await;
                    }
                    ClientFrame::Request { id, command } => match command {
                        Command::ListLinks => {
                            write_frame(
                                channel.as_ref(),
                                &ServerFrame::Response {
                                    id,
                                    result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
                                },
                            )
                            .await;
                        }
                        Command::ListDirs { .. } => {
                            let sender = match list_dirs_tx.lock() {
                                Ok(mut guard) => guard.take(),
                                Err(poisoned) => poisoned.into_inner().take(),
                            };
                            if let Some(tx) = sender {
                                let _ = tx.send(());
                            }
                        }
                        _ => {
                            write_frame(
                                channel.as_ref(),
                                &ServerFrame::Response {
                                    id,
                                    result: RpcResult::Err(ErrorCode::Forbidden.into()),
                                },
                            )
                            .await;
                        }
                    },
                    ClientFrame::Hello { .. } => {}
                }
            }
        }
    }
}

#[tokio::test]
async fn handshake_rpc_heartbeat_resume_and_dedup() {
    let kp = Arc::new(NoiseKeypair::generate().expect("kp"));
    let hub_pub = kp.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", kp).await.expect("监听");
    let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
    let url = format!("ws://{}", listener.local_addr());
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("占用端口");
    let dead_url = format!("ws://{}", dead.local_addr().expect("地址"));
    drop(dead);

    let (hello_tx, mut hello_rx) = mpsc::channel(8);
    let (stop_tx, stop_rx) = watch::channel(false);
    let (list_tx, list_rx) = oneshot::channel();
    let list_dirs_tx = Arc::new(Mutex::new(Some(list_tx)));
    let list_dirs_for_server = Arc::clone(&list_dirs_tx);

    tokio::spawn(async move {
        let mut generation = 0u32;
        let mut first_stop = Some(stop_rx);
        loop {
            let channel = match listener.accept().await {
                Ok(channel) => channel,
                Err(_) => break,
            };
            generation = generation.saturating_add(1);
            let hello_tx = hello_tx.clone();
            let stop = if generation == 1 {
                first_stop.take()
            } else {
                None
            };
            let list_dirs_tx = Arc::clone(&list_dirs_for_server);
            tokio::spawn(drive_conn(
                channel,
                generation,
                hello_tx,
                stop,
                list_dirs_tx,
            ));
        }
    });

    let pool = Arc::new(HubPool::with_timing(dialer, fast_timing()));
    let mut events = pool.subscribe();
    let missing = pool
        .send_command("missing", Command::ListLinks)
        .await
        .expect_err("未知 Hub");
    assert!(matches!(missing, ConnectorError::HubNotFound(_)));

    pool.connect(HubConfig {
        hub_id: "h1".into(),
        name: "本机".into(),
        lan_urls: vec![dead_url, url],
        relay_url: None,
        hub_pub_key: Some(hub_pub),
        token: Some("tok".into()),
        network_mode: Default::default(),
    })
    .await
    .expect("启动连接");

    let links = pool
        .send_command("h1", Command::ListLinks)
        .await
        .expect("握手后立即 RPC");
    assert_eq!(links, Reply::Links { links: vec![] });

    let denied = pool
        .send_command("h1", Command::ListProcesses)
        .await
        .expect_err("远端错误");
    assert!(matches!(denied, ConnectorError::Remote(ref e) if e.code == ErrorCode::Forbidden));

    let hello = timeout(Duration::from_secs(2), hello_rx.recv())
        .await
        .expect("等待首次握手")
        .expect("握手通道");
    assert_eq!(hello.generation, 1);
    assert_eq!(hello.since_seq, None);
    assert_eq!(hello.token.as_deref(), Some("tok"));

    let seqs = timeout(Duration::from_secs(2), async {
        let mut seqs = Vec::new();
        let mut state_changes_during_events = 0usize;
        loop {
            match next_event(&mut events).await {
                HubEvent::Envelope { envelope, .. } => {
                    seqs.push(envelope.seq);
                    if envelope.seq == 3 {
                        return (seqs, state_changes_during_events);
                    }
                }
                HubEvent::StateChanged {
                    state:
                        ConnectionState::Connected {
                            latency_ms: None, ..
                        },
                    ..
                } => {
                    // 仅首次握手后允许一次 latency_ms=None 的 Connected，事件本身不应重复触发。
                    state_changes_during_events += 1;
                }
                HubEvent::StateChanged { .. } | HubEvent::StreamLagged { .. } => {}
            }
        }
    })
    .await
    .expect("等待首连事件");
    assert_eq!(seqs.0, vec![3], "首次连接应丢弃不大于 Welcome 游标的事件");
    assert!(seqs.1 <= 1, "普通流式事件不应重复广播 StateChanged");
    assert!(matches!(
        pool.state("h1").await,
        Some(ConnectionState::Connected { latest_seq: 3, .. })
    ));

    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ConnectionState::Connected {
                server,
                latency_ms: Some(latency),
                ..
            }) = pool.state("h1").await
            {
                assert_eq!(server.name, "dev");
                assert!(latency < 2_000);
                return;
            }
            let _ = next_event(&mut events).await;
        }
    })
    .await
    .expect("心跳延迟");

    stop_tx.send(true).expect("断开第一段连接");
    let resumed = timeout(Duration::from_secs(3), hello_rx.recv())
        .await
        .expect("等待重连握手")
        .expect("重连握手");
    assert_eq!(resumed.generation, 2);
    assert_eq!(resumed.since_seq, Some(3));

    let replay = timeout(Duration::from_secs(2), async {
        let mut seqs = Vec::new();
        loop {
            if let HubEvent::Envelope { envelope, .. } = next_event(&mut events).await {
                seqs.push(envelope.seq);
                if envelope.seq == 4 {
                    return seqs;
                }
            }
        }
    })
    .await
    .expect("等待补齐事件");
    assert_eq!(replay, vec![4], "重连应去重已收到的序号并补齐新事件");

    let pool_rpc = Arc::clone(&pool);
    let pending = tokio::spawn(async move {
        pool_rpc
            .send_command("h1", Command::ListDirs { path: None })
            .await
    });
    timeout(Duration::from_secs(2), list_rx)
        .await
        .expect("等待挂起请求")
        .expect("挂起信号");
    pool.disconnect("h1").await.expect("断开");
    let disconnected = pending.await.expect("请求任务").expect_err("应被唤醒");
    assert!(matches!(disconnected, ConnectorError::Disconnected(_)));
    assert!(pool.state("h1").await.is_none());

    let extra = timeout(Duration::from_millis(300), hello_rx.recv()).await;
    assert!(extra.is_err(), "断开后不应再重连");
}

#[tokio::test]
async fn auth_error_does_not_reconnect() {
    let kp = Arc::new(NoiseKeypair::generate().expect("kp"));
    let hub_pub = kp.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", kp).await.expect("监听");
    let dialer: Arc<dyn Dialer> = Arc::new(MeshDialer);
    let url = format!("ws://{}", listener.local_addr());
    let (count_tx, mut count_rx) = mpsc::channel(4);
    tokio::spawn(async move {
        loop {
            let channel = match listener.accept().await {
                Ok(channel) => channel,
                Err(_) => break,
            };
            let _ = count_tx.send(()).await;
            tokio::spawn(async move {
                let _ = read_frame(channel.as_ref()).await;
                write_frame(
                    channel.as_ref(),
                    &ServerFrame::Rejected {
                        error: ErrorCode::Unauthorized.into(),
                    },
                )
                .await;
            });
        }
    });

    let pool = HubPool::with_timing(dialer, fast_timing());
    let mut events = pool.subscribe();
    pool.connect(HubConfig {
        hub_id: "h2".into(),
        name: "远端".into(),
        lan_urls: vec![url],
        relay_url: None,
        hub_pub_key: Some(hub_pub),
        token: Some("nope".into()),
        network_mode: Default::default(),
    })
    .await
    .expect("启动连接");

    timeout(Duration::from_secs(2), async {
        loop {
            if let HubEvent::StateChanged {
                state: ConnectionState::Disconnected { .. },
                ..
            } = next_event(&mut events).await
            {
                break;
            }
        }
    })
    .await
    .expect("应进入断开");
    assert!(matches!(
        pool.state("h2").await,
        Some(ConnectionState::Disconnected { reason: Some(ref e) }) if e.code == ErrorCode::Unauthorized
    ));
    timeout(Duration::from_secs(1), count_rx.recv())
        .await
        .expect("至少一次接入")
        .expect("接入计数");
    let again = timeout(Duration::from_millis(400), count_rx.recv()).await;
    assert!(again.is_err(), "鉴权失败后不应重连");
    let err = pool.disconnect("missing").await.expect_err("未知 Hub");
    assert!(matches!(err, ConnectorError::HubNotFound(_)));
}

#[tokio::test]
async fn lan_failure_falls_back_to_relay_and_reports_via() {
    use mesh_transport::{Endpoint, TransportError};

    struct RelayFallbackDialer {
        relay_target_url: String,
    }

    #[async_trait::async_trait]
    impl Dialer for RelayFallbackDialer {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            match endpoint {
                Endpoint::LanWs { .. } => MeshDialer.connect(endpoint).await,
                Endpoint::WssRelay {
                    expected_pub_key, ..
                } => {
                    MeshDialer
                        .connect(&Endpoint::LanWs {
                            url: self.relay_target_url.clone(),
                            expected_pub_key: expected_pub_key.clone(),
                        })
                        .await
                }
            }
        }
    }

    let kp = Arc::new(NoiseKeypair::generate().expect("kp"));
    let hub_pub = kp.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", kp).await.expect("监听");
    let relay_target_url = format!("ws://{}", listener.local_addr());
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("占用端口");
    let dead_url = format!("ws://{}", dead.local_addr().expect("地址"));
    drop(dead);

    let (hello_tx, _hello_rx) = mpsc::channel(4);
    let list_dirs_tx = Arc::new(Mutex::new(None));
    tokio::spawn(async move {
        if let Ok(ch) = listener.accept().await {
            drive_conn(ch, 1, hello_tx, None, list_dirs_tx).await;
        }
    });

    let dialer: Arc<dyn Dialer> = Arc::new(RelayFallbackDialer { relay_target_url });
    let pool = HubPool::with_timing(dialer, fast_timing());
    pool.connect(HubConfig {
        hub_id: "h-relay".into(),
        name: "远程".into(),
        lan_urls: vec![dead_url],
        relay_url: Some("wss://relay.example.com".into()),
        hub_pub_key: Some(hub_pub),
        token: Some("tok".into()),
        network_mode: Default::default(),
    })
    .await
    .expect("连接");

    let links = pool
        .send_command("h-relay", Command::ListLinks)
        .await
        .expect("ListLinks");
    assert_eq!(links, Reply::Links { links: vec![] });
    assert!(matches!(
        pool.state("h-relay").await,
        Some(ConnectionState::Connected {
            via: crate::traits::ConnectionVia::Relay,
            ..
        })
    ));

    // 已在线的同一 Hub 再次提交配对码必须被拒绝，防止误自配对或覆盖凭证。
    let dup_code = mesh_transport::PairingPayload {
        version: 1,
        node_id: "h-relay".into(),
        name: "远程".into(),
        hub_pub_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        lan_addrs: vec!["127.0.0.1:1".into()],
        relay_url: None,
        secret: "sec".into(),
        expires_at: i64::MAX,
    }
    .encode()
    .expect("编码配对码");
    let dup_err = pool
        .pair(&dup_code, "重复设备")
        .await
        .expect_err("应拒绝重复配对");
    assert!(dup_err.to_string().contains("无需重复配对"));
    pool.disconnect("h-relay").await.expect("断开");
}
