//! 单连接弹性回归测试共用的内存通道与脚本化拨号器。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ClientFrame, PROTOCOL_VERSION, ServerFrame, ServerInfo};
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::time::timeout;

use crate::conn::{ConnArgs, ConnTiming, PendingRpc, spawn_conn};
use crate::frames::FrameSlots;
use crate::traits::{ConnectionState, HubConfig, HubEvent, NetworkMode};

pub(super) const BOUND: Duration = Duration::from_secs(3);

fn test_server() -> ServerInfo {
    ServerInfo {
        node_id: "hub-r".into(),
        name: "Hub".into(),
        version: "0.1.0".into(),
        platform: "test".into(),
        data_dir: "/tmp/.meshagent".into(),
        log_path: "/tmp/.meshagent/server.log".into(),
    }
}

fn welcome_frame(latest_seq: u64) -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: test_server(),
        latest_seq,
        link: None,
    }
}

/// 可精确操控收发帧与关闭/取消信号的双端内存通道。
struct MockChannel {
    label: &'static str,
    out_tx: mpsc::UnboundedSender<ClientFrame>,
    in_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

pub(super) struct MockPeer {
    out_rx: mpsc::UnboundedReceiver<ClientFrame>,
    in_tx: mpsc::UnboundedSender<Option<Vec<u8>>>,
    closed: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

impl MockPeer {
    pub(super) fn send(&self, frame: &ServerFrame) {
        let bytes = serde_json::to_vec(frame).expect("序列化服务端帧");
        let _ = self.in_tx.send(Some(bytes));
    }

    pub(super) fn close_inbound(&self) {
        let _ = self.in_tx.send(None);
    }

    pub(super) async fn next_frame(&mut self) -> ClientFrame {
        timeout(BOUND, self.out_rx.recv())
            .await
            .expect("等待客户端帧超时")
            .expect("客户端写端已关闭")
    }

    pub(super) async fn wait_closed(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        timeout(BOUND, self.close_notify.notified())
            .await
            .expect("等待通道关闭超时");
    }
}

pub(super) fn mock_pair(label: &'static str) -> (Box<dyn Channel>, MockPeer) {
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
    });
    let peer = MockPeer {
        out_rx,
        in_tx,
        closed,
        close_notify,
    };
    (ch, peer)
}

#[async_trait]
impl Channel for MockChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        let frame: ClientFrame = serde_json::from_slice(&payload).expect("反序列化客户端帧");
        let _ = self.out_tx.send(frame);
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

pub(super) struct ScriptedDialer {
    lan_queue: Mutex<VecDeque<DialStep>>,
    relay_queue: Mutex<VecDeque<DialStep>>,
    pub(super) lan_dials: Arc<AtomicUsize>,
    pub(super) relay_dials: Arc<AtomicUsize>,
}

pub(super) enum DialStep {
    Ready(Box<dyn Channel>),
    Err(&'static str),
    WaitDrop(Arc<Notify>, Arc<AtomicBool>, Arc<Notify>),
}

impl ScriptedDialer {
    pub(super) fn new() -> Self {
        Self {
            lan_queue: Mutex::new(VecDeque::new()),
            relay_queue: Mutex::new(VecDeque::new()),
            lan_dials: Arc::new(AtomicUsize::new(0)),
            relay_dials: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn push_lan(&self, step: DialStep) {
        self.lan_queue.lock().unwrap().push_back(step);
    }

    pub(super) fn push_relay(&self, step: DialStep) {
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

pub(super) struct TestConn {
    pub(super) events: broadcast::Receiver<HubEvent>,
    pub(super) state_rx: watch::Receiver<(ConnectionState, u64)>,
    pub(super) frames: Arc<FrameSlots>,
    pub(super) rpc_tx: mpsc::Sender<PendingRpc>,
    pub(super) cancel_tx: watch::Sender<bool>,
    pub(super) wake_tx: watch::Sender<u64>,
    pub(super) join: tokio::task::JoinHandle<()>,
}

pub(super) fn spawn_test_conn(
    dialer: Arc<dyn Dialer>,
    config: HubConfig,
    timing: ConnTiming,
) -> TestConn {
    let (events, events_rx) = broadcast::channel(64);
    let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let (rpc_tx, rpc_rx) = mpsc::channel(16);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (wake_tx, wake_rx) = watch::channel(0u64);
    let frames = Arc::new(FrameSlots::default());
    let active_gens = Arc::new(std::sync::Mutex::new(std::collections::HashMap::from([(
        config.hub_id.clone(),
        1u64,
    )])));
    let join = spawn_conn(
        ConnArgs {
            config,
            dialer,
            events_tx: events,
            frames: Arc::clone(&frames),
            cursors: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            active_gens,
            conn_gen: 1,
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
        frames,
        rpc_tx,
        cancel_tx,
        wake_tx,
        join,
    }
}

pub(super) fn lan_config() -> HubConfig {
    HubConfig {
        hub_id: "hub-r".into(),
        name: "Hub".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: None,
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: NetworkMode::LanOnly,
    }
}

pub(super) fn auto_config(mode: NetworkMode) -> HubConfig {
    HubConfig {
        hub_id: "hub-r".into(),
        name: "Hub".into(),
        lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
        relay_url: Some("wss://relay.invalid".into()),
        hub_pub_key: Some("pk".into()),
        token: Some("tok".into()),
        network_mode: mode,
    }
}

pub(super) async fn wait_state(
    rx: &mut broadcast::Receiver<HubEvent>,
    pred: impl Fn(&ConnectionState) -> bool,
) -> ConnectionState {
    timeout(BOUND, async {
        loop {
            if let Ok(HubEvent::StateChanged { state, .. }) = rx.recv().await
                && pred(&state)
            {
                return state;
            }
        }
    })
    .await
    .expect("等待连接状态超时")
}

pub(super) async fn finish_hello(peer: &mut MockPeer, latest_seq: u64) {
    assert!(matches!(peer.next_frame().await, ClientFrame::Hello { .. }));
    peer.send(&welcome_frame(latest_seq));
}
