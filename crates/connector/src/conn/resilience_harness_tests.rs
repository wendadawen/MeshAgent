//! 单连接回归测试共用的内存通道、脚本化拨号器与握手/RPC 夹具。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ClientFrame, Command, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame, ServerInfo,
};
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

use crate::conn::{ConnArgs, ConnTiming, PendingRpc, spawn_conn};
use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubEvent, NetworkMode};

pub(crate) const BOUND: Duration = Duration::from_secs(3);

fn welcome_frame(latest_seq: u64) -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: "hub-r".into(),
            name: "Hub".into(),
            version: "0.1.0".into(),
            platform: "test".into(),
            data_dir: "/tmp/.meshagent".into(),
            log_path: "/tmp/.meshagent/server.log".into(),
        },
        latest_seq,
        link: None,
        lan_addrs: Vec::new(),
    }
}

pub(crate) enum SendGateMode {
    Any,
    Request,
    Heartbeat,
}

struct SendGate {
    mode: SendGateMode,
    started: Option<Arc<Notify>>,
    rx: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

/// 可精确操控收发帧、写阻塞门禁、分片写进度与关闭信号的双端内存通道。
pub(crate) struct MockChannel {
    label: &'static str,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    in_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
    send_gate: Option<SendGate>,
    progress: Option<(Instant, Arc<AtomicU64>)>,
    read_progress: Option<(Instant, Arc<AtomicU64>)>,
}

pub(crate) struct MockPeer {
    out_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    in_tx: mpsc::UnboundedSender<Option<Vec<u8>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

impl MockPeer {
    pub(crate) fn send(&self, frame: &ServerFrame) {
        let bytes = serde_json::to_vec(frame).expect("序列化服务端帧");
        let _ = self.in_tx.send(Some(bytes));
    }

    pub(crate) fn close_inbound(&self) {
        let _ = self.in_tx.send(None);
    }

    pub(crate) async fn next_raw(&mut self) -> Vec<u8> {
        timeout(BOUND, self.out_rx.recv())
            .await
            .expect("等待客户端字节超时")
            .expect("客户端写端已关闭")
    }

    pub(crate) async fn next_frame(&mut self) -> ClientFrame {
        let payload = self.next_raw().await;
        serde_json::from_slice(&payload).expect("反序列化客户端帧")
    }

    pub(crate) fn try_next_raw(&mut self) -> Result<Vec<u8>, mpsc::error::TryRecvError> {
        self.out_rx.try_recv()
    }

    pub(crate) async fn wait_closed(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        timeout(BOUND, self.close_notify.notified())
            .await
            .expect("等待通道关闭超时");
    }
}

pub(crate) fn mock_pair(label: &'static str) -> (Box<MockChannel>, MockPeer) {
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    let close_notify = Arc::new(Notify::new());
    let ch = Box::new(MockChannel {
        label,
        out_tx,
        in_rx: tokio::sync::Mutex::new(in_rx),
        closed: Arc::clone(&closed),
        close_notify: Arc::clone(&close_notify),
        send_gate: None,
        progress: None,
        read_progress: None,
    });
    let peer = MockPeer {
        out_rx,
        in_tx,
        closed,
        close_notify,
    };
    (ch, peer)
}

impl MockChannel {
    pub(crate) fn with_send_gate(
        mut self,
        mode: SendGateMode,
        rx: oneshot::Receiver<()>,
        started: Option<Arc<Notify>>,
    ) -> Self {
        self.send_gate = Some(SendGate {
            mode,
            started,
            rx: tokio::sync::Mutex::new(Some(rx)),
        });
        self
    }

    pub(crate) fn with_progress(mut self, base: Instant, progress_us: Arc<AtomicU64>) -> Self {
        self.progress = Some((base, progress_us));
        self
    }

    pub(crate) fn with_read_progress(mut self, base: Instant, read_us: Arc<AtomicU64>) -> Self {
        self.read_progress = Some((base, read_us));
        self
    }
}

#[async_trait]
impl Channel for MockChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        let should_gate = match self.send_gate.as_ref().map(|g| &g.mode) {
            None => false,
            Some(SendGateMode::Any) => true,
            Some(SendGateMode::Request) => {
                matches!(
                    serde_json::from_slice::<ClientFrame>(&payload),
                    Ok(ClientFrame::Request { .. })
                )
            }
            Some(SendGateMode::Heartbeat) => {
                matches!(
                    serde_json::from_slice::<ClientFrame>(&payload),
                    Ok(ClientFrame::Heartbeat { .. })
                )
            }
        };
        let _ = self.out_tx.send(payload);
        if should_gate
            && let Some(gate) = &self.send_gate
            && let Some(rx) = gate.rx.lock().await.take()
        {
            if let Some(started) = &gate.started {
                started.notify_one();
            }
            let _ = rx.await;
        }
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut rx = self.in_rx.lock().await;
        match rx.recv().await {
            Some(Some(bytes)) => Ok(Some(bytes)),
            Some(None) | None => Ok(None),
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
        Ok(())
    }

    fn peer_label(&self) -> String {
        self.label.to_owned()
    }

    fn last_write_progress(&self) -> Option<Instant> {
        let (base, us) = self.progress.as_ref()?;
        let val = us.load(Ordering::Acquire);
        (val > 0).then(|| *base + Duration::from_micros(val))
    }

    fn last_read_progress(&self) -> Option<Instant> {
        let (base, us) = self.read_progress.as_ref()?;
        let val = us.load(Ordering::Acquire);
        (val > 0).then(|| *base + Duration::from_micros(val))
    }
}

struct DropSignal {
    dropped: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

pub(crate) struct ScriptedDialer {
    lan_queue: Mutex<VecDeque<DialStep>>,
    relay_queue: Mutex<VecDeque<DialStep>>,
    pub(crate) lan_dials: Arc<AtomicUsize>,
    pub(crate) relay_dials: Arc<AtomicUsize>,
}

pub(crate) enum DialStep {
    Ready(Box<dyn Channel>),
    Err(&'static str),
    WaitDrop(Arc<Notify>, Arc<AtomicBool>, Arc<Notify>),
}

impl ScriptedDialer {
    pub(crate) fn new() -> Self {
        Self {
            lan_queue: Mutex::new(VecDeque::new()),
            relay_queue: Mutex::new(VecDeque::new()),
            lan_dials: Arc::new(AtomicUsize::new(0)),
            relay_dials: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn single(ch: Box<dyn Channel>) -> Arc<Self> {
        let dialer = Self::new();
        dialer.push_lan(DialStep::Ready(ch));
        Arc::new(dialer)
    }

    pub(crate) fn push_lan(&self, step: DialStep) {
        self.lan_queue.lock().unwrap().push_back(step);
    }

    pub(crate) fn push_relay(&self, step: DialStep) {
        self.relay_queue.lock().unwrap().push_back(step);
    }
}

#[async_trait]
impl Dialer for ScriptedDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        let step = match endpoint {
            Endpoint::LanWs { .. } => {
                self.lan_dials.fetch_add(1, Ordering::Relaxed);
                self.lan_queue.lock().unwrap().pop_front()
            }
            Endpoint::WssRelay { .. } => {
                self.relay_dials.fetch_add(1, Ordering::Relaxed);
                self.relay_queue.lock().unwrap().pop_front()
            }
        };
        match step {
            Some(DialStep::Ready(ch)) => Ok(ch),
            Some(DialStep::Err(msg)) => Err(TransportError::Connect(msg.into())),
            None => Err(TransportError::Connect("no scripted step".into())),
            Some(DialStep::WaitDrop(started, dropped, drop_notify)) => {
                let _guard = DropSignal {
                    dropped,
                    notify: drop_notify,
                };
                started.notify_waiters();
                std::future::pending().await
            }
        }
    }
}

pub(crate) struct TestConn {
    pub(crate) events: broadcast::Receiver<HubEvent>,
    pub(crate) state_rx: watch::Receiver<(ConnectionState, u64)>,
    pub(crate) active_gens: Arc<Mutex<HashMap<String, u64>>>,
    pub(crate) rpc_tx: mpsc::Sender<PendingRpc>,
    pub(crate) cancel_tx: watch::Sender<bool>,
    pub(crate) wake_tx: watch::Sender<crate::conn::WakeSignal>,
    pub(crate) join: tokio::task::JoinHandle<()>,
}

pub(crate) fn spawn_test_conn(
    dialer: Arc<dyn Dialer>,
    config: HubConfig,
    timing: ConnTiming,
) -> TestConn {
    let events = crate::pool::EventBus::new(64);
    let events_rx = events.subscribe_public();
    let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (rpc_tx, rpc_rx) = mpsc::channel(16);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (wake_tx, wake_rx) = watch::channel(crate::conn::WakeSignal::default());
    let active_gens = Arc::new(Mutex::new(HashMap::from([(config.hub_id.clone(), 1u64)])));
    let join = spawn_conn(
        ConnArgs {
            config,
            dialer,
            events_tx: events,
            cursors: Arc::new(Mutex::new(HashMap::new())),
            active_gens: Arc::clone(&active_gens),
            hub_names: Arc::new(Mutex::new(HashMap::new())),
            hub_lan_urls: Arc::new(Mutex::new(HashMap::new())),
            conn_gen: 1,
            live_conn_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            initial_seq: 0,
            initial_synced: false,
            timing,
        },
        state_tx,
        rpc_rx,
        cancel_rx,
        wake_rx,
    );
    TestConn {
        events: events_rx,
        state_rx,
        active_gens,
        rpc_tx,
        cancel_tx,
        wake_tx,
        join,
    }
}

pub(crate) fn test_config(mode: NetworkMode, relay_url: Option<&str>) -> HubConfig {
    HubConfig {
        hub_id: "hub-r".into(),
        name: "Hub".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: relay_url.map(str::to_owned),
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: mode,
    }
}

pub(crate) fn lan_config() -> HubConfig {
    test_config(NetworkMode::LanOnly, None)
}

pub(crate) fn auto_config(mode: NetworkMode) -> HubConfig {
    test_config(mode, Some("wss://relay.invalid"))
}

pub(crate) async fn wait_state(
    rx: &mut broadcast::Receiver<HubEvent>,
    pred: impl Fn(&ConnectionState) -> bool,
) -> ConnectionState {
    timeout(BOUND, async {
        loop {
            match rx.recv().await {
                Ok(HubEvent::StateChanged { state, .. }) if pred(&state) => return state,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("连接事件通道已关闭"),
            }
        }
    })
    .await
    .expect("等待连接状态超时")
}

pub(crate) async fn finish_hello(peer: &mut MockPeer, latest_seq: u64) {
    assert!(matches!(peer.next_frame().await, ClientFrame::Hello { .. }));
    peer.send(&welcome_frame(latest_seq));
}

pub(crate) async fn connect_and_ack(
    peer: &mut MockPeer,
    events: &mut broadcast::Receiver<HubEvent>,
    state_rx: &watch::Receiver<(ConnectionState, u64)>,
    latest_seq: u64,
) -> u64 {
    finish_hello(peer, latest_seq).await;
    wait_state(events, |s| matches!(s, ConnectionState::Connected { .. })).await;
    let ClientFrame::Heartbeat { ts } = peer.next_frame().await else {
        panic!("预期首次心跳");
    };
    peer.send(&ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: Vec::new(),
    });
    wait_state(events, |s| {
        matches!(
            s,
            ConnectionState::Connected {
                latency_ms: Some(_),
                ..
            }
        )
    })
    .await;
    state_rx.borrow().1
}

pub(crate) async fn submit_rpc(
    rpc_tx: &mpsc::Sender<PendingRpc>,
    session_epoch: u64,
    command: Command,
    ttl: Duration,
) -> oneshot::Receiver<Result<Reply, ConnectorError>> {
    let (reply_tx, reply_rx) = oneshot::channel();
    rpc_tx
        .send(PendingRpc {
            session_epoch,
            command,
            deadline: Instant::now() + ttl,
            reply_tx,
        })
        .await
        .expect("提交 RPC");
    reply_rx
}

pub(crate) fn empty_links_response(id: u64) -> ServerFrame {
    ServerFrame::Response {
        id,
        result: RpcResult::Ok(Box::new(Reply::Links { links: vec![] })),
    }
}
