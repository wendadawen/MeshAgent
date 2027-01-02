use super::*;
use async_trait::async_trait;
use mesh_protocol::{ClientFrame, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame, ServerInfo};
use mesh_transport::TransportError;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};

struct MemChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
}

#[async_trait]
impl Channel for MemChannel {
    async fn send(&self, frame: Vec<u8>) -> Result<(), TransportError> {
        self.tx.send(frame).map_err(|_| TransportError::Closed)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.rx.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        "local-pair-test".into()
    }
}

fn mem_pair() -> (MemChannel, MemChannel) {
    let (a_tx, a_rx) = mpsc::unbounded_channel();
    let (b_tx, b_rx) = mpsc::unbounded_channel();
    (
        MemChannel {
            tx: a_tx,
            rx: AsyncMutex::new(b_rx),
        },
        MemChannel {
            tx: b_tx,
            rx: AsyncMutex::new(a_rx),
        },
    )
}

fn sample_welcome(node_id: &str, protocol_version: u16) -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version,
        server: ServerInfo {
            node_id: node_id.into(),
            name: "本机".into(),
            version: "0.1.0".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: String::new(),
        },
        link: None,
        latest_seq: 0,
        lan_addrs: Vec::new(),
    }
}

struct SingleDialer(
    std::sync::Mutex<Option<Box<dyn Channel>>>,
    std::sync::Mutex<Option<Endpoint>>,
);

#[async_trait]
impl Dialer for SingleDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        *self.1.lock().unwrap() = Some(endpoint.clone());
        self.0
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| TransportError::Connect("used".into()))
    }
}

#[test]
fn loopback_ws_url_rejects_non_loopback_and_wss() {
    for ok in [
        "ws://127.0.0.1:39771/ws",
        "WS://127.0.0.2:8080/ws",
        "ws://[::1]:39771/ws",
        "ws://[::ffff:127.0.0.1]:39771/ws",
        "ws://localhost:39771/ws",
    ] {
        assert!(is_loopback_ws_url(ok), "应允许 {ok}");
    }
    for bad in [
        "wss://127.0.0.1:39771/ws",
        "ws://10.0.0.2:39771/ws",
        "ws://192.168.1.5:39771/ws",
        "ws://user@127.0.0.1:39771/ws",
        "ws://127.0.0.1:0/ws",
        "ws://example.com:39771/ws",
        "http://127.0.0.1:39771/ws",
    ] {
        assert!(!is_loopback_ws_url(bad), "应拒绝 {bad}");
    }
}

#[tokio::test]
async fn pair_local_pins_pub_key_and_returns_hub_config() {
    let (client_ch, server_ch) = mem_pair();
    let dialer = Arc::new(SingleDialer(
        std::sync::Mutex::new(Some(Box::new(client_ch))),
        std::sync::Mutex::new(None),
    ));
    let pool = HubPool::new(dialer.clone());

    let server = tokio::spawn(async move {
        let hello: ClientFrame =
            serde_json::from_slice(&server_ch.recv().await.unwrap().unwrap()).unwrap();
        assert!(matches!(hello, ClientFrame::Hello { token: None, .. }));
        server_ch
            .send(serde_json::to_vec(&sample_welcome("node-1", PROTOCOL_VERSION)).unwrap())
            .await
            .unwrap();
        let req: ClientFrame =
            serde_json::from_slice(&server_ch.recv().await.unwrap().unwrap()).unwrap();
        match req {
            ClientFrame::Request {
                id: 1,
                command: Command::PairLocalHost { secret, link_name },
            } => {
                assert_eq!(secret, "sec-123");
                assert_eq!(link_name, "MacBook");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        let resp = ServerFrame::Response {
            id: 1,
            result: RpcResult::Ok(Box::new(Reply::Paired {
                token: "tok-abc".into(),
            })),
        };
        server_ch
            .send(serde_json::to_vec(&resp).unwrap())
            .await
            .unwrap();
    });

    let cfg = pool
        .pair_local_guarded(
            "演示 Hub",
            "node-1",
            "pub-key-b64",
            "ws://127.0.0.1:39771/ws",
            "sec-123",
            "MacBook",
        )
        .await
        .map(|(hub, _, _)| hub)
        .expect("本机配对应成功");
    server.await.unwrap();

    assert_eq!(cfg.hub_id, "node-1");
    assert_eq!(cfg.name, "演示 Hub");
    assert_eq!(cfg.lan_urls, vec!["ws://127.0.0.1:39771/ws"]);
    assert_eq!(cfg.relay_url, None);
    assert_eq!(cfg.hub_pub_key.as_deref(), Some("pub-key-b64"));
    assert_eq!(cfg.token.as_deref(), Some("tok-abc"));
    let dialed = dialer.1.lock().unwrap().take().unwrap();
    assert!(matches!(
        dialed,
        Endpoint::LanWs {
            expected_pub_key: Some(pk),
            ..
        } if pk == "pub-key-b64"
    ));
}

#[tokio::test]
async fn pair_local_rejects_protocol_version_mismatch() {
    let (client_ch, server_ch) = mem_pair();
    let server = tokio::spawn(async move {
        let _ = server_ch.recv().await;
        server_ch
            .send(
                serde_json::to_vec(&sample_welcome("node-1", PROTOCOL_VERSION.wrapping_add(1)))
                    .unwrap(),
            )
            .await
            .unwrap();
    });
    let err = exchange_local_pair(&client_ch, "sec", "Mac", Duration::from_secs(1))
        .await
        .expect_err("协议版本不一致应拒绝本机配对");
    assert!(matches!(
        err,
        ConnectorError::Remote(ref payload) if payload.code == ErrorCode::ProtocolMismatch
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn pair_local_dedups_concurrent_calls_and_rejects_connecting_slot() {
    struct GateDialer {
        dials: AtomicUsize,
        entered: Notify,
        release: Notify,
        ch: std::sync::Mutex<Option<Box<dyn Channel>>>,
    }

    #[async_trait]
    impl Dialer for GateDialer {
        async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
            self.dials.fetch_add(1, Ordering::Relaxed);
            self.entered.notify_one();
            self.release.notified().await;
            self.ch
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| TransportError::Connect("used".into()))
        }
    }

    let (client_ch, server_ch) = mem_pair();
    let dialer = Arc::new(GateDialer {
        dials: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Notify::new(),
        ch: std::sync::Mutex::new(Some(Box::new(client_ch))),
    });
    let pool = Arc::new(HubPool::new(dialer.clone()));

    let server = tokio::spawn(async move {
        let _ = server_ch.recv().await;
        server_ch
            .send(serde_json::to_vec(&sample_welcome("node-dup", PROTOCOL_VERSION)).unwrap())
            .await
            .unwrap();
        let _ = server_ch.recv().await;
        let resp = ServerFrame::Response {
            id: 1,
            result: RpcResult::Ok(Box::new(Reply::Paired {
                token: "tok-once".into(),
            })),
        };
        server_ch
            .send(serde_json::to_vec(&resp).unwrap())
            .await
            .unwrap();
    });

    let pool_first = Arc::clone(&pool);
    let first = tokio::spawn(async move {
        pool_first
            .pair_local_guarded(
                "本机",
                "node-dup",
                "pk",
                "ws://127.0.0.1:39771/ws",
                "sec",
                "Mac",
            )
            .await
            .map(|(hub, _, _)| hub)
    });
    dialer.entered.notified().await;

    let second_err = pool
        .pair_local_guarded(
            "本机",
            "node-dup",
            "pk",
            "ws://127.0.0.1:39771/ws",
            "sec",
            "Mac",
        )
        .await
        .map(|(hub, _, _)| hub)
        .expect_err("并发同 Hub pair_local 必须拒绝重入");
    assert!(matches!(
        second_err,
        ConnectorError::Remote(ref payload) if payload.code == ErrorCode::RateLimited
    ));

    dialer.release.notify_one();
    let cfg = first.await.unwrap().expect("首个 pair_local 应成功");
    assert_eq!(cfg.token.as_deref(), Some("tok-once"));
    assert_eq!(dialer.dials.load(Ordering::Relaxed), 1, "只允许拨号一次");
    server.await.unwrap();

    // 若槽位已进入 Connecting，pair_local 必须拒绝且不得签发重复 Link。
    let _rx = pool.insert_test_slot("node-dup", ConnectionState::Connecting);
    let connecting_err = pool
        .pair_local_guarded(
            "本机",
            "node-dup",
            "pk",
            "ws://127.0.0.1:39771/ws",
            "sec",
            "Mac",
        )
        .await
        .map(|(hub, _, _)| hub)
        .expect_err("Connecting 槽位存在时应拒绝 pair_local");
    assert!(matches!(
        connecting_err,
        ConnectorError::Remote(ref payload) if payload.code == ErrorCode::InvalidInput
    ));
    assert_eq!(dialer.dials.load(Ordering::Relaxed), 1);
    pool.remove_test_slot("node-dup");
}
