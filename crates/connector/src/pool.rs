//! 多 Hub 连接池。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{Command, PairingPayload, Reply};
use mesh_transport::{Transport, lan_url};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::conn::{ConnArgs, ConnTiming, PendingRpc, spawn_conn};
use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubConnector, HubEvent};

struct HubSlot {
    cancel_tx: watch::Sender<bool>,
    state_rx: watch::Receiver<ConnectionState>,
    rpc_tx: mpsc::Sender<PendingRpc>,
    join: StdMutex<Option<JoinHandle<()>>>,
}

/// Link 原生端共享的多 Hub 连接池。
pub struct HubPool {
    transport: Arc<dyn Transport>,
    events_tx: broadcast::Sender<HubEvent>,
    hubs: StdMutex<HashMap<String, HubSlot>>,
    timing: ConnTiming,
}

impl HubPool {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self::with_timing(transport, ConnTiming::default())
    }

    pub(crate) fn with_timing(transport: Arc<dyn Transport>, timing: ConnTiming) -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            transport,
            events_tx,
            hubs: StdMutex::new(HashMap::new()),
            timing,
        }
    }

    /// 用配对码换取凭证：以未配对身份临时连上 Hub 兑换后立即断开，返回带凭证、可直接连接的配置。
    pub async fn pair(&self, code: &str, link_name: &str) -> Result<HubConfig, ConnectorError> {
        let payload = PairingPayload::decode(code)
            .map_err(|err| ConnectorError::InvalidPairingCode(err.to_string()))?;
        let mut hub = HubConfig {
            hub_id: payload.node_id,
            name: payload.name,
            lan_urls: payload.lan_addrs.iter().map(|addr| lan_url(addr)).collect(),
            relay_url: payload.relay_url,
            token: None,
        };
        let probe_id = format!("pairing:{}", hub.hub_id);
        self.connect(HubConfig {
            hub_id: probe_id.clone(),
            ..hub.clone()
        })
        .await?;
        let redeem = Command::RedeemPairingCode {
            code: code.to_owned(),
            link_name: link_name.to_owned(),
        };
        let reply = self.send_command(&probe_id, redeem).await;
        self.stop_hub(&probe_id).await;
        match reply {
            Ok(Reply::Paired { token, .. }) => {
                hub.token = Some(token);
                Ok(hub)
            }
            Ok(other) => Err(ConnectorError::Transport(format!(
                "配对返回了意外结果: {other:?}"
            ))),
            Err(ConnectorError::Disconnected(_) | ConnectorError::Timeout(_)) => Err(
                ConnectorError::Transport(format!("无法连接 {}", hub.lan_urls.join("、"))),
            ),
            Err(err) => Err(err),
        }
    }

    async fn stop_hub(&self, hub_id: &str) -> bool {
        let slot = {
            let mut hubs = lock(&self.hubs);
            hubs.remove(hub_id)
        };
        let Some(slot) = slot else {
            return false;
        };
        let _ = slot.cancel_tx.send(true);
        let handle = lock(&slot.join).take();
        drop(slot);
        let Some(mut handle) = handle else {
            return true;
        };
        if tokio::time::timeout(Duration::from_secs(2), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
        true
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

async fn wait_ready(
    state_rx: &mut watch::Receiver<ConnectionState>,
    hub_id: &str,
    limit: Duration,
) -> Result<(), ConnectorError> {
    if let Some(result) = ready_result(&state_rx.borrow(), hub_id) {
        return result;
    }
    let wait = state_rx.wait_for(|state| {
        matches!(
            state,
            ConnectionState::Connected { .. } | ConnectionState::Disconnected { .. }
        )
    });
    let reached = tokio::time::timeout(limit, wait).await;
    match reached {
        Ok(Ok(state)) => ready_result(&state, hub_id)
            .unwrap_or_else(|| Err(ConnectorError::Disconnected(hub_id.to_owned()))),
        _ => Err(ConnectorError::Disconnected(hub_id.to_owned())),
    }
}

fn ready_result(state: &ConnectionState, hub_id: &str) -> Option<Result<(), ConnectorError>> {
    match state {
        ConnectionState::Connected { .. } => Some(Ok(())),
        ConnectionState::Disconnected {
            reason: Some(reason),
        } => Some(Err(ConnectorError::Remote(reason.clone()))),
        ConnectionState::Disconnected { reason: None } => {
            Some(Err(ConnectorError::Disconnected(hub_id.to_owned())))
        }
        _ => None,
    }
}

#[async_trait]
impl HubConnector for HubPool {
    async fn connect(&self, config: HubConfig) -> Result<(), ConnectorError> {
        self.stop_hub(&config.hub_id).await;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (state_tx, state_rx) = watch::channel(ConnectionState::Connecting);
        let (rpc_tx, rpc_rx) = mpsc::channel(64);
        let args = ConnArgs {
            config: config.clone(),
            transport: Arc::clone(&self.transport),
            events_tx: self.events_tx.clone(),
            timing: self.timing,
        };
        let join = spawn_conn(args, state_tx, rpc_rx, cancel_rx);
        lock(&self.hubs).insert(
            config.hub_id,
            HubSlot {
                cancel_tx,
                state_rx,
                rpc_tx,
                join: StdMutex::new(Some(join)),
            },
        );
        Ok(())
    }

    async fn disconnect(&self, hub_id: &str) -> Result<(), ConnectorError> {
        if self.stop_hub(hub_id).await {
            Ok(())
        } else {
            Err(ConnectorError::HubNotFound(hub_id.to_owned()))
        }
    }

    async fn state(&self, hub_id: &str) -> Option<ConnectionState> {
        lock(&self.hubs)
            .get(hub_id)
            .map(|slot| slot.state_rx.borrow().clone())
    }

    async fn send_command(&self, hub_id: &str, command: Command) -> Result<Reply, ConnectorError> {
        let (rpc_tx, mut state_rx) = {
            let hubs = lock(&self.hubs);
            let slot = hubs
                .get(hub_id)
                .ok_or_else(|| ConnectorError::HubNotFound(hub_id.to_owned()))?;
            (slot.rpc_tx.clone(), slot.state_rx.clone())
        };
        wait_ready(&mut state_rx, hub_id, self.timing.connect_wait).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        rpc_tx
            .send(PendingRpc { command, reply_tx })
            .await
            .map_err(|_| ConnectorError::Disconnected(hub_id.to_owned()))?;
        match tokio::time::timeout(self.timing.request_timeout, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectorError::Disconnected(hub_id.to_owned())),
            Err(_) => Err(ConnectorError::Timeout(hub_id.to_owned())),
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use mesh_protocol::{
        ClientFrame, Command, ErrorCode, Event, EventEnvelope, PROTOCOL_VERSION, Reply, RpcResult,
        ServerFrame, ServerInfo,
    };
    use mesh_transport::{Channel, LanTransport, Transport};
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio::time::timeout;

    use super::*;
    use crate::traits::HubEvent;

    fn fast_timing() -> ConnTiming {
        ConnTiming {
            heartbeat_interval: Duration::from_millis(30),
            heartbeat_timeout: Duration::from_millis(300),
            request_timeout: Duration::from_secs(2),
            handshake_timeout: Duration::from_secs(2),
            connect_wait: Duration::from_secs(2),
            backoff_initial: Duration::from_millis(30),
            backoff_max: Duration::from_millis(200),
        }
    }

    fn server_info() -> ServerInfo {
        ServerInfo {
            node_id: "node-1".into(),
            name: "dev".into(),
            version: "0.1.0".into(),
            platform: "test".into(),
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
                link_id: None,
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
                            Command::Ping => {
                                write_frame(
                                    channel.as_ref(),
                                    &ServerFrame::Response {
                                        id,
                                        result: RpcResult::Ok(Box::new(Reply::Pong { server_time: 42 })),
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
        let transport = Arc::new(LanTransport::new());
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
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

        let pool = Arc::new(HubPool::with_timing(transport, fast_timing()));
        let mut events = pool.subscribe();
        let missing = pool
            .send_command("missing", Command::Ping)
            .await
            .expect_err("未知 Hub");
        assert!(matches!(missing, ConnectorError::HubNotFound(_)));

        pool.connect(HubConfig {
            hub_id: "h1".into(),
            name: "本机".into(),
            lan_urls: vec![dead_url, url],
            relay_url: None,
            token: Some("tok".into()),
        })
        .await
        .expect("启动连接");

        let pong = pool
            .send_command("h1", Command::Ping)
            .await
            .expect("握手后立即 RPC");
        assert_eq!(pong, Reply::Pong { server_time: 42 });

        let denied = pool
            .send_command("h1", Command::ServerInfo)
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
                    HubEvent::StateChanged { .. } => {}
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
        let transport = Arc::new(LanTransport::new());
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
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

        let pool = HubPool::with_timing(transport, fast_timing());
        let mut events = pool.subscribe();
        pool.connect(HubConfig {
            hub_id: "h2".into(),
            name: "远端".into(),
            lan_urls: vec![url],
            relay_url: None,
            token: Some("nope".into()),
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
}
