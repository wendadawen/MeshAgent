//! Connector 剩余缺陷永久确定性回归测试（store、pair、pool 取消安全、bridge 与 RPC 快速失败）。

use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use mesh_protocol::{ClientFrame, Command, ErrorCode, PROTOCOL_VERSION, ServerFrame, ServerInfo};
use mesh_transport::{Channel, Dialer, Endpoint, NoiseKeypair, PairingPayload, TransportError};
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

use mesh_connector::{
    BridgeEventDto, ConnectionState, ConnectorError, FileHubStore, HubClient, HubConfig,
    HubNetworkPatch, HubPool, run_event_forwarder,
};

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MockChannel {
    in_tx: mpsc::Sender<Vec<u8>>,
    out_rx: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
}

#[async_trait]
impl Channel for MockChannel {
    async fn send(&self, bytes: Vec<u8>) -> Result<(), TransportError> {
        self.in_tx
            .send(bytes)
            .await
            .map_err(|_| TransportError::Connect("closed".into()))
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.out_rx.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        "mock".into()
    }
}

struct MockPeer {
    out_tx: mpsc::Sender<Vec<u8>>,
    in_rx: mpsc::Receiver<Vec<u8>>,
}

impl MockPeer {
    fn pair() -> (Box<dyn Channel>, Self) {
        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(64);
        (
            Box::new(MockChannel {
                in_tx,
                out_rx: tokio::sync::Mutex::new(out_rx),
            }),
            Self { out_tx, in_rx },
        )
    }

    async fn next_frame(&mut self) -> Result<ClientFrame, Box<dyn Error>> {
        let bytes = timeout(Duration::from_secs(2), self.in_rx.recv())
            .await?
            .ok_or("通道已关闭")?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn send(&self, frame: &ServerFrame) -> TestResult {
        let bytes = serde_json::to_vec(frame)?;
        self.out_tx.send(bytes).await?;
        Ok(())
    }
}

#[derive(Default)]
struct QueueDialer {
    chans: Mutex<VecDeque<Box<dyn Channel>>>,
}

impl QueueDialer {
    fn push(&self, ch: Box<dyn Channel>) {
        self.chans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(ch);
    }
}

#[async_trait]
impl Dialer for QueueDialer {
    async fn connect(&self, _: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        self.chans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or_else(|| TransportError::Connect("no mock channel".into()))
    }
}

fn sample_server(id: &str, name: &str) -> ServerInfo {
    ServerInfo {
        node_id: id.into(),
        name: name.into(),
        version: "0.8.0".into(),
        platform: "macos".into(),
        data_dir: "/tmp".into(),
        log_path: "/tmp/s.log".into(),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn store_rejects_symlink_without_chmod_and_heals_mode_and_inode_swap() -> TestResult {
    use std::os::unix::fs::{PermissionsExt, symlink};

    // BUG-167: hubs-v4.json 为符号链接时只读 list_hubs 严禁跟随或 chmod 外部目标文件。
    let dir = TempDir::new("mesh-store-symlink")?;
    let target = dir.0.join("host-secret.txt");
    std::fs::write(&target, b"[]")?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
    symlink(&target, dir.0.join("hubs-v4.json"))?;

    let store = Arc::new(FileHubStore::in_app_dir(&dir.0));
    let client = HubClient::new(
        Arc::new(HubPool::new(Arc::new(QueueDialer::default()))),
        store,
    );
    assert!(client.list_hubs().await.is_err(), "必须拒绝符号链接");
    let mode = std::fs::metadata(&target)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o644, "只读查询严禁篡改符号链接目标文件权限");

    // BUG-239: 外部 chmod 0o644 必须立即击穿缓存并自愈收紧回 0o600；
    // 同 mtime 等长原子替换新 inode 必须返回最新公钥 Pin。
    let dir2 = TempDir::new("mesh-store-stamp")?;
    let store2 = Arc::new(FileHubStore::in_app_dir(&dir2.0));
    let client2 = HubClient::new(
        Arc::new(HubPool::new(Arc::new(QueueDialer::default()))),
        Arc::clone(&store2),
    );
    let hub_file = dir2.0.join("hubs-v4.json");
    let json_a = r#"[{"hub_id":"h1","name":"A","lan_urls":["ws://127.0.0.1:1/ws"],"relay_url":null,"hub_pub_key":"KEY_AAA","token":"tok1","network_mode":"auto"}]"#;
    let json_b = r#"[{"hub_id":"h1","name":"A","lan_urls":["ws://127.0.0.1:1/ws"],"relay_url":null,"hub_pub_key":"KEY_BBB","token":"tok1","network_mode":"auto"}]"#;
    assert_eq!(json_a.len(), json_b.len());
    std::fs::write(&hub_file, json_a)?;
    assert_eq!(client2.list_hubs().await?.len(), 1);
    assert!(client2.has_pinned_hub("h1", "KEY_AAA").await?);

    std::fs::set_permissions(&hub_file, std::fs::Permissions::from_mode(0o644))?;
    let _ = client2.list_hubs().await?;
    let healed_mode = std::fs::metadata(&hub_file)?.permissions().mode() & 0o777;
    assert_eq!(
        healed_mode, 0o600,
        "外部 chmod 0o644 后必须自愈收紧回 0o600"
    );

    let old_mtime = std::fs::metadata(&hub_file)?.modified()?;
    let replacement = dir2.0.join("replace.tmp");
    std::fs::write(&replacement, json_b)?;
    std::fs::File::options()
        .write(true)
        .open(&replacement)?
        .set_modified(old_mtime)?;
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&replacement, &hub_file)?;
    assert!(
        !client2.has_pinned_hub("h1", "KEY_AAA").await?,
        "新 inode 等长同 mtime 替换不得返回陈旧公钥 Pin"
    );
    assert!(client2.has_pinned_hub("h1", "KEY_BBB").await?);
    Ok(())
}

#[test]
fn store_concurrent_instances_do_not_delete_each_others_tmp_files() -> TestResult {
    // BUG-243: 同进程多个 FileHubStore 并发写盘不得互删活跃 .tmp 致 ENOENT。
    let dir = TempDir::new("mesh-store-conc")?;
    let seed_json = r#"[{"hub_id":"shared","name":"S","lan_urls":["ws://127.0.0.1:1/ws"],"relay_url":null,"hub_pub_key":null,"token":"t","network_mode":"auto"}]"#;
    std::fs::write(dir.0.join("hubs-v4.json"), seed_json)?;
    let writers: Vec<_> = (0..8)
        .map(|i| {
            let path = dir.0.clone();
            std::thread::spawn(move || -> Result<(), String> {
                let pool = Arc::new(HubPool::new(Arc::new(QueueDialer::default())));
                let store = Arc::new(FileHubStore::in_app_dir(&path));
                let client = HubClient::new(pool, store);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                for j in 0..10 {
                    let url = format!("wss://r{i}-{j}.example.com");
                    let patch: HubNetworkPatch =
                        serde_json::from_value(serde_json::json!({ "relayUrl": url }))
                            .map_err(|e| e.to_string())?;
                    let _ = rt.block_on(client.update_hub_network("shared", patch));
                }
                Ok(())
            })
        })
        .collect();
    for w in writers {
        w.join().map_err(|_| "writer thread failed")??;
    }
    let final_bytes = std::fs::read(dir.0.join("hubs-v4.json"))?;
    let parsed: Vec<HubConfig> = serde_json::from_slice(&final_bytes)?;
    assert_eq!(parsed.len(), 1);
    let leftover_tmps = std::fs::read_dir(&dir.0)?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftover_tmps, 0);
    Ok(())
}

#[tokio::test]
async fn pair_rejects_empty_node_id_secret_and_blank_relay_url() -> TestResult {
    // BUG-240: 杜绝空 hub_id / 空 secret / 纯空白中继地址通过配对落盘。
    let kp = NoiseKeypair::generate()?;
    let pool = HubPool::new(Arc::new(QueueDialer::default()));
    let valid_base = PairingPayload {
        version: 1,
        node_id: "node-1".into(),
        name: "Hub".into(),
        lan_addrs: vec!["127.0.0.1:39771".into()],
        relay_url: None,
        hub_pub_key: kp.public_base64(),
        secret: "once-secret".into(),
        expires_at: 1_900_000_000,
    };
    let mut empty_id = valid_base.clone();
    empty_id.node_id = "   ".into();
    assert!(matches!(
        pool.pair(&empty_id.encode()?, "Mac").await,
        Err(ConnectorError::InvalidPairingCode(_))
    ));
    let mut empty_secret = valid_base.clone();
    empty_secret.secret = String::new();
    assert!(matches!(
        pool.pair(&empty_secret.encode()?, "Mac").await,
        Err(ConnectorError::InvalidPairingCode(_))
    ));
    let mut blank_relay = valid_base;
    blank_relay.relay_url = Some("   ".into());
    assert!(matches!(
        pool.pair(&blank_relay.encode()?, "Mac").await,
        Err(ConnectorError::InvalidPairingCode(_))
    ));
    Ok(())
}

#[tokio::test]
async fn update_hub_network_recovers_disconnected_invalid_input_slot() -> TestResult {
    // BUG-242: 无端点进入 Disconnected(InvalidInput) 后切回 Auto 必须热切恢复重连。
    let dir = TempDir::new("mesh-recover-noep")?;
    let store = Arc::new(FileHubStore::in_app_dir(&dir.0));
    let seed = r#"[{"hub_id":"h-rec","name":"R","lan_urls":["ws://127.0.0.1:39771/ws"],"relay_url":null,"hub_pub_key":null,"token":"t","network_mode":"relay_only"}]"#;
    std::fs::write(dir.0.join("hubs-v4.json"), seed)?;

    let dialer = Arc::new(QueueDialer::default());
    let (ch, mut peer) = MockPeer::pair();
    dialer.push(ch);
    let pool = Arc::new(HubPool::new(dialer));
    let client = HubClient::new(Arc::clone(&pool), store);

    client.connect("h-rec").await?;
    timeout(Duration::from_secs(2), async {
        while !matches!(
            pool.state("h-rec").await,
            Some(ConnectionState::Disconnected {
                reason: Some(ref err)
            }) if err.code == ErrorCode::InvalidInput
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let patch: HubNetworkPatch =
        serde_json::from_value(serde_json::json!({ "networkMode": "auto" }))?;
    client.update_hub_network("h-rec", patch).await?;
    assert!(matches!(
        peer.next_frame().await?,
        ClientFrame::Hello { .. }
    ));
    peer.send(&ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: sample_server("h-rec", "R"),
        latest_seq: 1,
        link: None,
        lan_addrs: Vec::new(),
    })
    .await?;
    wait_connected(&pool, "h-rec").await?;
    pool.disconnect("h-rec").await?;
    Ok(())
}

fn sample_cfg(id: &str, mode: &str) -> Result<HubConfig, Box<dyn Error>> {
    Ok(HubConfig {
        hub_id: id.into(),
        name: "C".into(),
        lan_urls: vec!["ws://127.0.0.1:39771/ws".into()],
        relay_url: None,
        hub_pub_key: None,
        token: Some("tok".into()),
        network_mode: serde_json::from_value(serde_json::json!(mode))?,
    })
}

async fn wait_connected(pool: &HubPool, id: &str) -> TestResult {
    timeout(Duration::from_secs(2), async {
        while !matches!(
            pool.state(id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

async fn wait_disconnected_event(
    rx: &mut tokio::sync::broadcast::Receiver<mesh_connector::HubEvent>,
    target: &str,
) -> TestResult {
    timeout(Duration::from_secs(1), async {
        loop {
            if matches!(
                rx.recv().await,
                Ok(mesh_connector::HubEvent::StateChanged {
                    hub_id,
                    state: ConnectionState::Disconnected { .. },
                }) if hub_id == target
            ) {
                break;
            }
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_connect_and_disconnect_stay_consistent_and_send_command_fails_fast() -> TestResult
{
    // BUG-196 + BUG-668 + BUG-672: 取消 connect/disconnect 不留僵尸代际或泄漏旧游标，
    // 断线时在途 send_command 立即返回 Disconnected 而非挂起等待超时。
    struct SlowCloseChannel {
        in_tx: mpsc::Sender<Vec<u8>>,
        out_rx: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
        closing: Arc<Notify>,
    }
    #[async_trait]
    impl Channel for SlowCloseChannel {
        async fn send(&self, bytes: Vec<u8>) -> Result<(), TransportError> {
            self.in_tx
                .send(bytes)
                .await
                .map_err(|_| TransportError::Connect("closed".into()))
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(self.out_rx.lock().await.recv().await)
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closing.notify_waiters();
            std::future::pending().await
        }
        fn peer_label(&self) -> String {
            "slow-close".into()
        }
    }
    let make_slow = |d: &QueueDialer, n: &Arc<Notify>| {
        let (itx, irx) = mpsc::channel(16);
        let (otx, orx) = mpsc::channel(16);
        d.push(Box::new(SlowCloseChannel {
            in_tx: itx,
            out_rx: tokio::sync::Mutex::new(orx),
            closing: Arc::clone(n),
        }));
        (irx, otx)
    };
    let w9 = serde_json::to_vec(&ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: sample_server("h-cancel", "C"),
        latest_seq: 9,
        link: None,
        lan_addrs: Vec::new(),
    })?;
    let cfg = sample_cfg("h-cancel", "lan_only")?;

    // 1. BUG-672: 在途 send_command 在断线瞬间立即返回 Disconnected。
    let (c1, d1) = (Arc::new(Notify::new()), Arc::new(QueueDialer::default()));
    let (mut irx1, otx1) = make_slow(&d1, &c1);
    let pool = Arc::new(HubPool::new(d1));
    pool.connect(cfg.clone()).await?;
    let _ = timeout(Duration::from_secs(2), irx1.recv()).await?;
    otx1.send(w9.clone()).await?;
    wait_connected(&pool, "h-cancel").await?;
    let rpc_pool = Arc::clone(&pool);
    let rpc_task =
        tokio::spawn(async move { rpc_pool.send_command("h-cancel", Command::ListLinks).await });
    let _ = timeout(Duration::from_secs(2), irx1.recv()).await?;
    drop(otx1);
    assert!(matches!(
        timeout(Duration::from_secs(1), rpc_task).await??,
        Err(ConnectorError::Disconnected(_))
    ));
    pool.disconnect("h-cancel").await?;

    // 2. BUG-196 + BUG-668: 取消 connect 替换后必须清理僵尸代际、发 Disconnected 且 remove_hub 干净退出。
    let (c2, d2) = (Arc::new(Notify::new()), Arc::new(QueueDialer::default()));
    let (mut irx2, otx2) = make_slow(&d2, &c2);
    let p2 = Arc::new(HubPool::new(d2));
    let mut ev2 = p2.subscribe();
    p2.connect(cfg.clone()).await?;
    let _ = timeout(Duration::from_secs(2), irx2.recv()).await?;
    otx2.send(w9.clone()).await?;
    wait_connected(&p2, "h-cancel").await?;
    let mut next_cfg = cfg.clone();
    next_cfg.relay_url = Some("wss://new.example.com".into());
    {
        let fut = p2.connect(next_cfg);
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => return Err("不应在 close 挂起时完成".into()),
            _ = c2.notified() => {}
        }
    }
    wait_disconnected_event(&mut ev2, "h-cancel").await?;
    let dir_rm = TempDir::new("mesh-rm-after-cancel")?;
    HubClient::new(
        Arc::clone(&p2),
        Arc::new(FileHubStore::in_app_dir(&dir_rm.0)),
    )
    .remove_hub("h-cancel")
    .await?;
    assert!(p2.state("h-cancel").await.is_none());

    // 3. BUG-196: 取消 disconnect() 仍须清除旧 since_seq 游标，防新连接继承旧游标。
    let (c3, d3) = (Arc::new(Notify::new()), Arc::new(QueueDialer::default()));
    let (mut irx3, otx3) = make_slow(&d3, &c3);
    let (ch4, mut peer4) = MockPeer::pair();
    d3.push(ch4);
    let p3 = Arc::new(HubPool::new(d3));
    let mut ev3 = p3.subscribe();
    p3.connect(cfg.clone()).await?;
    let _ = timeout(Duration::from_secs(2), irx3.recv()).await?;
    otx3.send(w9).await?;
    wait_connected(&p3, "h-cancel").await?;
    {
        let fut = p3.disconnect("h-cancel");
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => return Err("不应在 close 挂起时完成".into()),
            _ = c3.notified() => {}
        }
    }
    wait_disconnected_event(&mut ev3, "h-cancel").await?;
    p3.connect(cfg).await?;
    assert!(matches!(
        peer4.next_frame().await?,
        ClientFrame::Hello {
            since_seq: None,
            ..
        }
    ));
    p3.disconnect("h-cancel").await?;
    Ok(())
}

#[tokio::test]
async fn stream_lagged_dto_preserves_latest_seq_and_update_network_survives_cancel() -> TestResult {
    // BUG-444: BridgeEventDto::StreamLagged 必须携带 latest_seq。
    let dto = BridgeEventDto::StreamLagged {
        hub_id: Some("h1".into()),
        latest_seq: Some(88),
    };
    assert_eq!(serde_json::to_value(&dto)?["latestSeq"], 88);

    // BUG-366: HubClient::update_hub_network 被取消后后台仍完成落盘与连接池更新。
    let dir = TempDir::new("mesh-upd-cancel")?;
    let store = Arc::new(FileHubStore::in_app_dir(&dir.0));
    let seed = r#"[{"hub_id":"h-upd","name":"U","lan_urls":["ws://127.0.0.1:39771/ws"],"relay_url":null,"hub_pub_key":null,"token":"t","network_mode":"relay_only"}]"#;
    std::fs::write(dir.0.join("hubs-v4.json"), seed)?;
    let dialer = Arc::new(QueueDialer::default());
    let (ch, mut peer) = MockPeer::pair();
    dialer.push(ch);
    let pool = Arc::new(HubPool::new(dialer));
    let client = HubClient::new(Arc::clone(&pool), Arc::clone(&store));
    client.connect("h-upd").await?;
    timeout(Duration::from_secs(2), async {
        while !matches!(
            pool.state("h-upd").await,
            Some(ConnectionState::Disconnected { .. })
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    let patch: HubNetworkPatch =
        serde_json::from_value(serde_json::json!({ "networkMode": "auto" }))?;
    let fut = client.update_hub_network("h-upd", patch);
    let _ = timeout(Duration::from_nanos(1), fut).await;
    assert!(matches!(
        peer.next_frame().await?,
        ClientFrame::Hello { .. }
    ));
    let hubs = client.list_hubs().await?;
    assert_eq!(
        serde_json::to_value(hubs[0].network_mode)?,
        serde_json::json!("auto")
    );

    // 验证 forwarder 对 StreamLagged 透传 latest_seq。
    let (ev_tx, mut ev_rx) = mpsc::channel(16);
    let fwd = tokio::spawn(run_event_forwarder(
        Arc::clone(&pool),
        Arc::clone(&store),
        move |ev| {
            let _ = ev_tx.try_send(ev);
        },
    ));
    tokio::task::yield_now().await;
    peer.send(&ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: sample_server("h-upd", "U"),
        latest_seq: 10,
        link: None,
        lan_addrs: Vec::new(),
    })
    .await?;
    timeout(Duration::from_secs(2), async {
        while let Some(ev) = ev_rx.recv().await {
            if matches!(
                ev,
                BridgeEventDto::StateChanged {
                    ref hub_id,
                    connection: ConnectionState::Connected { .. },
                } if hub_id == "h-upd"
            ) {
                break;
            }
        }
    })
    .await?;
    peer.send(&ServerFrame::StreamResync { latest_seq: 42 })
        .await?;
    timeout(Duration::from_secs(2), async {
        while let Some(ev) = ev_rx.recv().await {
            if matches!(
                ev,
                BridgeEventDto::StreamLagged {
                    hub_id: Some(ref id),
                    latest_seq: Some(42),
                } if id == "h-upd"
            ) {
                break;
            }
        }
    })
    .await?;
    pool.disconnect("h-upd").await?;
    drop(pool);
    drop(client);
    let _ = timeout(Duration::from_secs(2), fwd).await;
    Ok(())
}
