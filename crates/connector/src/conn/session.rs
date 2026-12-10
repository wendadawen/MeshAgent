//! 单次连接的握手、心跳、RPC 与事件去重。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, PROTOCOL_VERSION, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Endpoint, TransportError};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::traits::{ConnectionState, ConnectionVia, ConnectorError, HubConfig};

use super::{ConnMachine, PendingRpc, SessionEnd, until_cancelled};

/// 存在中继回退时单条局域网地址的快速探测上限，避免离开局域网后被 TCP SYN 超时拖慢。
pub(super) const LAN_FALLBACK_PROBE: Duration = Duration::from_secs(2);
/// 单连接最大同时在途 RPC 数量上限，防超时后堆积泄漏。
const MAX_PENDING_RPCS: usize = 256;

struct LiveView {
    server: mesh_protocol::ServerInfo,
    latest_seq: u64,
    latency_ms: Option<u64>,
    via: ConnectionVia,
}

enum Beat {
    Idle {
        next: Instant,
    },
    WaitAck {
        deadline: Instant,
    },
    /// 前后台切换等主动探活：仅接受时间戳 `>= token_ts` 的真实 `HeartbeatAck`，避免被旧缓冲帧误判成功。
    Probe {
        deadline: Instant,
        token_ts: i64,
    },
}

enum Wake {
    Cancel,
    ProbeNow,
    Incoming(Option<Result<Option<Vec<u8>>, TransportError>>),
    Rpc(Option<PendingRpc>),
    Timer,
}

struct ConnIo {
    incoming: mpsc::Receiver<Result<Option<Vec<u8>>, TransportError>>,
    outgoing: mpsc::Sender<Vec<u8>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl ConnIo {
    fn start(channel: Box<dyn Channel>) -> Self {
        let channel: Arc<dyn Channel> = Arc::from(channel);
        let reader_ch = Arc::clone(&channel);
        let writer_ch = channel;
        let (in_tx, incoming) = mpsc::channel(64);
        let (outgoing, mut out_rx) = mpsc::channel::<Vec<u8>>(MAX_PENDING_RPCS);
        let reader = tokio::spawn(async move {
            loop {
                let item = reader_ch.recv().await;
                let stop = !matches!(item, Ok(Some(_)));
                if in_tx.send(item).await.is_err() {
                    break;
                }
                if stop {
                    break;
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(payload) = out_rx.recv().await {
                if writer_ch.send(payload).await.is_err() {
                    break;
                }
            }
            let _ = writer_ch.close().await;
        });
        Self {
            incoming,
            outgoing,
            reader,
            writer,
        }
    }

    async fn shutdown(mut self) {
        drop(self.outgoing);
        if tokio::time::timeout(Duration::from_secs(1), &mut self.writer)
            .await
            .is_err()
        {
            self.writer.abort();
        }
        if tokio::time::timeout(Duration::from_secs(1), &mut self.reader)
            .await
            .is_err()
        {
            self.reader.abort();
        }
    }
}

impl ConnMachine {
    pub(super) async fn run_session(&mut self) -> SessionEnd {
        let (channel, via) = match self.open_channel().await {
            Ok(pair) => pair,
            Err(end) => return end,
        };
        let mut io = ConnIo::start(channel);
        let end = self.drive(&mut io, via).await;
        io.shutdown().await;
        end
    }

    async fn open_channel(&self) -> Result<(Box<dyn Channel>, ConnectionVia), SessionEnd> {
        let candidates = build_endpoints(&self.args.config);
        if candidates.is_empty() {
            return Err(SessionEnd::Lost("没有可用的局域网或中继地址".into()));
        }
        let mut last_error = String::from("连接失败");
        let mut relay_key_rejected: Option<String> = None;
        let mut lan_key_rejected: Option<String> = None;
        let mut relay_transient_failed = false;

        // 按连续的通道类型分组：同批局域网多网卡/VPN IP 并发竞速，避免 4G/5G 下串行超时拖爆中继回退。
        let mut groups: Vec<(ConnectionVia, Vec<Endpoint>)> = Vec::new();
        for (via, endpoint) in candidates {
            if let Some(last) = groups.last_mut()
                && last.0 == via
            {
                last.1.push(endpoint);
            } else {
                groups.push((via, vec![endpoint]));
            }
        }
        let group_count = groups.len();
        for (idx, (via, endpoints)) in groups.into_iter().enumerate() {
            let has_more = idx + 1 < group_count;
            let dial_limit = if matches!(via, ConnectionVia::Lan) && has_more {
                self.args.timing.handshake_timeout.min(LAN_FALLBACK_PROBE)
            } else {
                self.args.timing.handshake_timeout
            };
            match self.race_endpoints(endpoints, dial_limit).await {
                Ok(channel) => return Ok((channel, via)),
                Err(RaceError::Cancelled) => return Err(SessionEnd::Cancelled),
                Err(RaceError::KeyMismatch(detail)) => {
                    match via {
                        ConnectionVia::Relay => relay_key_rejected = Some(detail.clone()),
                        ConnectionVia::Lan => lan_key_rejected = Some(detail.clone()),
                    }
                    last_error = detail;
                }
                Err(RaceError::Transient(msg)) => {
                    if matches!(via, ConnectionVia::Relay) {
                        relay_transient_failed = true;
                    }
                    last_error = msg;
                }
            }
        }
        // 中继按 hub_id 精准路由，公钥失配必为中间人或 Hub 重置，立即 Rejected；
        // 若仅局域网旧 IP 遇公钥失配且中继遭遇临时断网抖动，则继续退避重连等待中继恢复。
        if let Some(detail) = relay_key_rejected {
            return Err(SessionEnd::Rejected(ErrorPayload::new(
                ErrorCode::HubKeyMismatch,
                detail,
            )));
        }
        if !relay_transient_failed && let Some(detail) = lan_key_rejected {
            return Err(SessionEnd::Rejected(ErrorPayload::new(
                ErrorCode::HubKeyMismatch,
                detail,
            )));
        }
        Err(SessionEnd::Lost(last_error))
    }

    /// 并发竞速同一组候选端点：任一成功立即胜出并中止其余在途探测，整体受同一上限超时约束。
    async fn race_endpoints(
        &self,
        endpoints: Vec<Endpoint>,
        dial_limit: Duration,
    ) -> Result<Box<dyn Channel>, RaceError> {
        let mut tasks = tokio::task::JoinSet::new();
        for endpoint in endpoints {
            let transport = Arc::clone(&self.args.transport);
            tasks.spawn(async move { transport.connect(&endpoint).await });
        }
        let deadline = tokio::time::sleep(dial_limit);
        tokio::pin!(deadline);
        let mut cancel_rx = self.cancel_rx.clone();
        let mut key_err: Option<String> = None;
        let mut last_err = String::from("建立通道超时");

        loop {
            tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => {
                    tasks.abort_all();
                    return Err(RaceError::Cancelled);
                }
                _ = &mut deadline => {
                    tasks.abort_all();
                    break;
                }
                next = tasks.join_next() => {
                    let Some(joined) = next else {
                        break;
                    };
                    match joined {
                        Ok(Ok(channel)) => {
                            tasks.abort_all();
                            return Ok(channel);
                        }
                        Ok(Err(TransportError::PublicKeyMismatch(detail))) => {
                            key_err = Some(detail.clone());
                            last_err = detail;
                        }
                        Ok(Err(err)) => {
                            last_err = err.to_string();
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        if let Some(detail) = key_err {
            Err(RaceError::KeyMismatch(detail))
        } else {
            Err(RaceError::Transient(last_err))
        }
    }

    async fn drive(&mut self, io: &mut ConnIo, via: ConnectionVia) -> SessionEnd {
        let view = match self.handshake(io, via).await {
            Ok(view) => view,
            Err(end) => return end,
        };
        self.publish_connected(&view);
        self.steady(io, view).await
    }

    async fn handshake(
        &mut self,
        io: &mut ConnIo,
        via: ConnectionVia,
    ) -> Result<LiveView, SessionEnd> {
        let since_seq = self.synced.then_some(self.last_seq);
        let hello = ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: self.args.config.token.clone(),
            since_seq,
        };
        send_client(&io.outgoing, &hello)?;
        let deadline = Instant::now() + self.args.timing.handshake_timeout;
        let mut cancel_rx = self.cancel_rx.clone();
        loop {
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
            };
            match wake {
                Wake::Cancel => return Err(SessionEnd::Cancelled),
                Wake::ProbeNow => {}
                Wake::Timer => return Err(SessionEnd::Lost("握手超时".into())),
                Wake::Rpc(_) => {}
                Wake::Incoming(Some(Ok(Some(bytes)))) => {
                    let frame = decode_server(&bytes)?;
                    match frame {
                        ServerFrame::Welcome {
                            server, latest_seq, ..
                        } => {
                            // 首次连接或 Hub 清库重建导致本地游标大于服务端最新序号时，对齐到 Welcome 序号。
                            if since_seq.is_none_or(|seq| seq > latest_seq) {
                                self.last_seq = latest_seq;
                            }
                            self.synced = true;
                            self.save_cursor();
                            self.attempt = 0;
                            self.backoff = self.args.timing.backoff_initial;
                            return Ok(LiveView {
                                server,
                                latest_seq,
                                latency_ms: None,
                                via,
                            });
                        }
                        ServerFrame::Rejected { error } => {
                            // 瞬态传输/限流类拒绝走指数退避重连，绝不永久终止自动重连。
                            if matches!(error.code, ErrorCode::Transport | ErrorCode::Timeout) {
                                return Err(SessionEnd::Lost(error.detail));
                            }
                            return Err(SessionEnd::Rejected(error));
                        }
                        _ => return Err(SessionEnd::Lost("握手响应无效".into())),
                    }
                }
                Wake::Incoming(Some(Ok(None))) => {
                    return Err(SessionEnd::Lost("握手时连接关闭".into()));
                }
                Wake::Incoming(Some(Err(err))) => return Err(SessionEnd::Lost(err.to_string())),
                Wake::Incoming(None) => return Err(SessionEnd::Lost("读通道已关闭".into())),
            }
        }
    }

    async fn steady(&mut self, io: &mut ConnIo, mut view: LiveView) -> SessionEnd {
        let mut pending = HashMap::<u64, tokio::sync::oneshot::Sender<_>>::new();
        let mut next_id = 1u64;
        let mut beat = Beat::Idle {
            next: Instant::now(),
        };
        let mut cancel_rx = self.cancel_rx.clone();
        let hub_id = self.args.slot_id.clone();
        let mut last_wall = std::time::SystemTime::now();
        let end = loop {
            // 检测 Android Doze / 系统休眠导致的壁钟跳变，立即缩短探活窗口避免假在线盲区；
            // 已处于主动 5s Probe 态时绝不覆写，防止把刚发出的快速探活冲回普通慢超时。
            let now_wall = std::time::SystemTime::now();
            if let Ok(delta) = now_wall.duration_since(last_wall)
                && delta > self.args.timing.heartbeat_interval
                && !matches!(beat, Beat::Probe { .. })
            {
                beat = Beat::Idle {
                    next: Instant::now(),
                };
            }
            last_wall = now_wall;

            let deadline = match beat {
                Beat::Idle { next } => next,
                Beat::WaitAck { deadline } | Beat::Probe { deadline, .. } => deadline,
            };
            // 控制面优先于高频入站流，防止持续推流饿死心跳与打断指令。
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                _ = self.args.wake.notified() => Wake::ProbeNow,
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                rpc = self.rpc_rx.recv() => Wake::Rpc(rpc),
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
            };
            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::ProbeNow => {
                    last_wall = std::time::SystemTime::now();
                    let token_ts = chrono::Utc::now().timestamp_millis();
                    let frame = ClientFrame::Heartbeat { ts: token_ts };
                    if let Err(end) = send_client(&io.outgoing, &frame) {
                        break end;
                    }
                    let probe_limit = self
                        .args
                        .timing
                        .heartbeat_timeout
                        .min(Duration::from_secs(5));
                    beat = Beat::Probe {
                        deadline: Instant::now() + probe_limit,
                        token_ts,
                    };
                }
                Wake::Incoming(item) => match item {
                    Some(Ok(Some(bytes))) => {
                        if let Err(end) = self.on_frame(&bytes, &mut view, &mut pending, &mut beat)
                        {
                            break end;
                        }
                    }
                    Some(Ok(None)) => break SessionEnd::Lost("连接已关闭".into()),
                    Some(Err(err)) => break SessionEnd::Lost(err.to_string()),
                    None => break SessionEnd::Lost("读通道已关闭".into()),
                },
                Wake::Rpc(None) => break SessionEnd::Cancelled,
                Wake::Rpc(Some(rpc)) => {
                    // 调用方已因超时放弃等待时跳过发送，避免断线积压的非幂等指令在重连后重复执行。
                    if rpc.reply_tx.is_closed() {
                        continue;
                    }
                    pending.retain(|_, tx| !tx.is_closed());
                    if pending.len() >= MAX_PENDING_RPCS {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Timeout("并发在途请求已达上限".into())));
                        continue;
                    }
                    let id = next_id;
                    next_id = next_id.saturating_add(1);
                    let frame = ClientFrame::Request {
                        id,
                        command: rpc.command,
                    };
                    if let Err(end) = send_client(&io.outgoing, &frame) {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(hub_id.clone())));
                        break end;
                    }
                    pending.insert(id, rpc.reply_tx);
                }
                Wake::Timer => match beat {
                    Beat::WaitAck { .. } | Beat::Probe { .. } => {
                        break SessionEnd::Lost("心跳超时".into());
                    }
                    Beat::Idle { .. } => {
                        pending.retain(|_, tx| !tx.is_closed());
                        let frame = ClientFrame::Heartbeat {
                            ts: chrono::Utc::now().timestamp_millis(),
                        };
                        if let Err(end) = send_client(&io.outgoing, &frame) {
                            break end;
                        }
                        beat = Beat::WaitAck {
                            deadline: Instant::now() + self.args.timing.heartbeat_timeout,
                        };
                    }
                },
            }
        };
        fail_pending(&mut pending, &hub_id);
        end
    }

    fn on_frame(
        &mut self,
        bytes: &[u8],
        view: &mut LiveView,
        pending: &mut HashMap<
            u64,
            tokio::sync::oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>,
        >,
        beat: &mut Beat,
    ) -> Result<(), SessionEnd> {
        match decode_server(bytes)? {
            ServerFrame::HeartbeatAck { ts } => {
                let now = chrono::Utc::now().timestamp_millis();
                view.latency_ms = Some(u64::try_from(now.saturating_sub(ts)).unwrap_or(0));
                let ack_ok = match beat {
                    Beat::WaitAck { .. } => true,
                    Beat::Probe { token_ts, .. } => ts >= *token_ts,
                    Beat::Idle { .. } => false,
                };
                if ack_ok {
                    *beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                self.publish_connected(view);
                Ok(())
            }
            ServerFrame::Response { id, result } => {
                // 收到真实下行响应即证明链路存活，避免高负载/移动网络抖动时误触发心跳超时。
                if matches!(beat, Beat::WaitAck { .. }) {
                    *beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                if let Some(waiter) = pending.remove(&id) {
                    let mapped = match result {
                        RpcResult::Ok(reply) => Ok(*reply),
                        RpcResult::Err(err) => Err(ConnectorError::Remote(err)),
                    };
                    let _ = waiter.send(mapped);
                }
                Ok(())
            }
            ServerFrame::Event { envelope } => {
                if matches!(beat, Beat::WaitAck { .. }) {
                    *beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                self.on_event(envelope, view);
                Ok(())
            }
            ServerFrame::Rejected { error } => Err(SessionEnd::Rejected(error)),
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
        // `seq == 0` 为工作区瞬态流式帧（PTY 字节、后台任务日志、CDP 画面），直接透传且不污染聊天续传游标。
        if envelope.seq == 0 {
            let _ = self.args.events_tx.send(crate::traits::HubEvent::Envelope {
                hub_id: self.args.slot_id.clone(),
                envelope,
            });
            return;
        }
        if envelope.seq <= self.last_seq {
            return;
        }
        self.last_seq = envelope.seq;
        self.synced = true;
        self.save_cursor();
        if envelope.seq > view.latest_seq {
            view.latest_seq = envelope.seq;
            // 仅静默刷新本地连接快照中的游标，避免流式吐字时向前端高频广播 StateChanged。
            self.state_tx.send_modify(|state| {
                if let ConnectionState::Connected { latest_seq, .. } = state {
                    *latest_seq = view.latest_seq;
                }
            });
        }
        let _ = self.args.events_tx.send(crate::traits::HubEvent::Envelope {
            hub_id: self.args.slot_id.clone(),
            envelope,
        });
    }

    fn publish_connected(&self, view: &LiveView) {
        self.publish(ConnectionState::Connected {
            server: view.server.clone(),
            latest_seq: view.latest_seq,
            latency_ms: view.latency_ms,
            via: view.via,
        });
    }
}

fn fail_pending(
    pending: &mut HashMap<
        u64,
        tokio::sync::oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>,
    >,
    hub_id: &str,
) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(ConnectorError::Disconnected(hub_id.to_owned())));
    }
}

fn send_client(tx: &mpsc::Sender<Vec<u8>>, frame: &ClientFrame) -> Result<(), SessionEnd> {
    let bytes =
        serde_json::to_vec(frame).map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    tx.try_send(bytes).map_err(|err| match err {
        mpsc::error::TrySendError::Full(_) => SessionEnd::Lost("发送队列已满，链路疑似失活".into()),
        mpsc::error::TrySendError::Closed(_) => SessionEnd::Lost("发送通道已关闭".into()),
    })
}

pub(super) fn build_endpoints(cfg: &HubConfig) -> Vec<(ConnectionVia, Endpoint)> {
    let pub_key = cfg.hub_pub_key.clone();
    let lan: Vec<_> = cfg
        .lan_urls
        .iter()
        .map(|url| {
            let ep = Endpoint::LanWs {
                url: url.clone(),
                expected_pub_key: pub_key.clone(),
            };
            (ConnectionVia::Lan, ep)
        })
        .collect();
    let relay = cfg
        .use_relay
        .then_some(cfg.relay_url.as_deref())
        .flatten()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|relay_url| {
            let ep = Endpoint::WssRelay {
                relay_url: relay_url.to_string(),
                node_id: cfg.hub_id.clone(),
                expected_pub_key: pub_key,
            };
            (ConnectionVia::Relay, ep)
        });
    let mut list = Vec::with_capacity(lan.len() + usize::from(relay.is_some()));
    if cfg.lan_first {
        list.extend(lan);
        list.extend(relay);
    } else {
        list.extend(relay);
        list.extend(lan);
    }
    list
}

enum RaceError {
    Cancelled,
    KeyMismatch(String),
    Transient(String),
}

fn decode_server(bytes: &[u8]) -> Result<ServerFrame, SessionEnd> {
    serde_json::from_slice(bytes).map_err(|err| SessionEnd::Lost(format!("解码失败: {err}")))
}
