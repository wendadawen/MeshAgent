//! 单次连接的握手、心跳、RPC 与事件去重。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

use crate::frames::FrameSlots;
use mesh_protocol::Event;
use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, RpcResult,
    ServerFrame,
};
use mesh_transport::Channel;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::traits::{ConnectionState, ConnectionVia, ConnectorError};

use super::routes::{DialError, dial_candidates};
use super::{ConnMachine, PendingRpc, SessionEnd, until_cancelled, wait_rewake, wait_wake};

/// 单连接最大同时在途 RPC 数量上限，防超时后堆积泄漏。
const MAX_PENDING_RPCS: usize = 256;
type Pending = HashMap<u64, oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>>;

impl SessionEnd {
    /// 仅服务端瞬态拒绝沿用断线退避；凭证、配对和协议错误必须等用户处理。
    fn from_rejection(error: ErrorPayload) -> Self {
        match error.code {
            ErrorCode::Storage
            | ErrorCode::Timeout
            | ErrorCode::Transport
            | ErrorCode::SessionBusy
            | ErrorCode::RateLimited => Self::Lost(error.detail),
            _ => Self::Rejected(error),
        }
    }
}

struct LiveView {
    server: mesh_protocol::ServerInfo,
    latest_seq: u64,
    latency_ms: Option<u64>,
    via: ConnectionVia,
    link: Option<LinkInfo>,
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

enum Incoming {
    Wire(Box<ServerFrame>),
    Preview(u64),
}

enum Wake {
    Cancel,
    ProbeNow,
    Incoming(Option<Result<Incoming, SessionEnd>>),
    Rpc(Option<PendingRpc>),
    Timer,
}

struct ConnTasks {
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for ConnTasks {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

struct ConnIo {
    incoming: mpsc::Receiver<Result<Incoming, SessionEnd>>,
    outgoing: mpsc::Sender<Vec<u8>>,
    tasks: Option<ConnTasks>,
}

impl ConnIo {
    fn start(channel: Box<dyn Channel>, frames: Arc<FrameSlots>, hub: String) -> Self {
        let channel: Arc<dyn Channel> = Arc::from(channel);
        let reader_ch = Arc::clone(&channel);
        let writer_ch = channel;
        let (in_tx, incoming) = mpsc::channel(64);
        let (outgoing, mut out_rx) = mpsc::channel::<Vec<u8>>(MAX_PENDING_RPCS);
        let reader = tokio::spawn(async move {
            loop {
                let item = match reader_ch.recv().await {
                    Ok(Some(bytes)) => decode_server(&bytes).map(|frame| match frame {
                        ServerFrame::Event { envelope }
                            if matches!(envelope.event, Event::WebScreencastFrame { .. }) =>
                        {
                            frames.offer(&hub, envelope).map(Incoming::Preview)
                        }
                        frame => {
                            if let ServerFrame::Event { envelope } = &frame {
                                match &envelope.event {
                                    Event::WebPreviewFailed { tab_id, .. } => {
                                        frames.detach(&hub, tab_id)
                                    }
                                    Event::WebTargetsChanged { owner_id, .. } => {
                                        frames.invalidate(&hub, owner_id)
                                    }
                                    _ => {}
                                }
                            }
                            Some(Incoming::Wire(Box::new(frame)))
                        }
                    }),
                    Ok(None) => Err(SessionEnd::Lost("连接已关闭".into())),
                    Err(err) => Err(SessionEnd::Lost(err.to_string())),
                };
                let Some(item) = item.transpose() else {
                    continue;
                };
                let stop = item.is_err();
                if in_tx.send(item).await.is_err() || stop {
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
            tasks: Some(ConnTasks { reader, writer }),
        }
    }

    async fn shutdown(mut self, end: &SessionEnd, pending: Pending, hub_id: &str) {
        if let Some(mut tasks) = self.tasks.take() {
            // 仅主动关闭允许有界排空。异常退出先取消写任务并等待其析构，不能在报错后继续发送旧命令。
            if !matches!(end, SessionEnd::Cancelled) {
                tasks.writer.abort();
            }
            drop(self.outgoing);
            if tokio::time::timeout(Duration::from_secs(1), &mut tasks.writer)
                .await
                .is_err()
            {
                tasks.writer.abort();
                let _ = (&mut tasks.writer).await;
            }
            tasks.reader.abort();
            let _ = (&mut tasks.reader).await;
        }
        fail_pending(pending, hub_id);
    }
}

impl ConnMachine {
    pub(super) async fn run_session(&mut self) -> SessionEnd {
        let (channel, via) = match self.open_channel().await {
            Ok(pair) => pair,
            Err(end) => return end,
        };
        let mut io = ConnIo::start(
            channel,
            Arc::clone(&self.args.frames),
            self.hub_id().to_owned(),
        );
        let mut pending = Pending::new();
        let end = match self.handshake(&mut io, via).await {
            Ok(view) => {
                self.session_seq = self.session_seq.wrapping_add(1).max(1);
                self.publish_connected(&view);
                self.steady(&mut io, view, &mut pending).await
            }
            Err(end) => end,
        };
        io.shutdown(&end, pending, self.hub_id()).await;
        self.args.frames.disconnect(self.hub_id());
        end
    }

    async fn open_channel(&mut self) -> Result<(Box<dyn Channel>, ConnectionVia), SessionEnd> {
        let _ = self.wake_rx.borrow_and_update();
        let rewake_ready_at = self
            .last_rewake
            .map(|t| t + self.args.timing.rewake_debounce);
        let mut cancel_rx = self.cancel_rx.clone();
        let mut wake_rx = self.wake_rx.clone();
        let dial = dial_candidates(
            &self.args.dialer,
            &self.args.config,
            self.args.timing.handshake_timeout,
            Some(&self.cancel_rx),
        );
        let res = tokio::select! {
            biased;
            _ = until_cancelled(&mut cancel_rx) => return Err(SessionEnd::Cancelled),
            _ = wait_rewake(&mut wake_rx, rewake_ready_at) => return Err(SessionEnd::Rewake),
            res = dial => res,
        };
        res.map_err(|err| match err {
            DialError::NoEndpoints => {
                let reason = match self.args.config.network_mode {
                    crate::NetworkMode::RelayOnly => {
                        "仅中继模式未配置中继地址，请切回自动或配置中继"
                    }
                    crate::NetworkMode::LanOnly => "仅局域网模式没有可用地址，请切回自动或重新配对",
                    crate::NetworkMode::Auto => "没有可用的局域网或中继地址",
                };
                SessionEnd::Rejected(ErrorPayload::new(ErrorCode::InvalidInput, reason))
            }
            DialError::Cancelled => SessionEnd::Cancelled,
            DialError::KeyMismatch(detail) => {
                SessionEnd::Rejected(ErrorPayload::new(ErrorCode::HubKeyMismatch, detail))
            }
            DialError::Transient(msg) => SessionEnd::Lost(msg),
        })
    }

    async fn handshake(
        &mut self,
        io: &mut ConnIo,
        via: ConnectionVia,
    ) -> Result<LiveView, SessionEnd> {
        let rewake_ready_at = self
            .last_rewake
            .map(|t| t + self.args.timing.rewake_debounce);
        let since_seq = self.synced.then_some(self.last_seq);
        let hello = ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: self.args.config.token.clone(),
            since_seq,
        };
        send_client(&io.outgoing, &hello)?;
        let deadline = Instant::now() + self.args.timing.handshake_timeout;
        let mut cancel_rx = self.cancel_rx.clone();
        tokio::select! {
            biased;
            _ = until_cancelled(&mut cancel_rx) => Err(SessionEnd::Cancelled),
            _ = wait_rewake(&mut self.wake_rx, rewake_ready_at) => Err(SessionEnd::Rewake),
            _ = tokio::time::sleep_until(deadline) => Err(SessionEnd::Lost("握手超时".into())),
            incoming = io.incoming.recv() => match incoming {
                Some(Ok(Incoming::Wire(frame))) => match *frame {
                    ServerFrame::Welcome {
                        server,
                        latest_seq,
                        link,
                        ..
                    } => {
                        // 首次连接或 Hub 清库重建导致本地游标大于服务端最新序号时，对齐到 Welcome 序号。
                        if since_seq.is_none_or(|seq| seq > latest_seq) {
                            self.last_seq = latest_seq;
                        }
                        self.synced = true;
                        self.save_cursor();
                        Ok(LiveView {
                            server,
                            latest_seq,
                            latency_ms: None,
                            via,
                            link,
                        })
                    }
                    ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
                    _ => Err(SessionEnd::Lost("握手响应无效".into())),
                },
                Some(Ok(Incoming::Preview(_))) => Err(SessionEnd::Lost("握手响应无效".into())),
                Some(Err(end)) => Err(end),
                None => Err(SessionEnd::Lost("读通道已关闭".into())),
            },
        }
    }

    async fn steady(
        &mut self,
        io: &mut ConnIo,
        mut view: LiveView,
        pending: &mut Pending,
    ) -> SessionEnd {
        // 排空拨号/握手期间残留的旧唤醒代际，杜绝建连第 0ms 误触发 5s 主动探活。
        let _ = self.wake_rx.borrow_and_update();
        let connected_at = Instant::now();
        let mut next_id = 1u64;
        let mut beat = Beat::Idle {
            next: Instant::now(),
        };
        let mut cancel_rx = self.cancel_rx.clone();
        let hub_id = self.hub_id().to_owned();
        let mut last_tick = (SystemTime::now(), Instant::now());
        let end = loop {
            let deadline = match beat {
                Beat::Idle { next } => next,
                Beat::WaitAck { deadline } | Beat::Probe { deadline, .. } => deadline,
            };
            // 控制面优先于高频入站流，防止持续推流饿死心跳与打断指令。
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                _ = wait_wake(&mut self.wake_rx) => Wake::ProbeNow,
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                rpc = self.rpc_rx.recv() => Wake::Rpc(rpc),
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
            };
            // 正常空闲等待也可能略长于心跳周期，仅以壁钟比单调时钟多走的时间判断休眠。
            let now = (SystemTime::now(), Instant::now());
            if !matches!(wake, Wake::Timer | Wake::ProbeNow)
                && !matches!(beat, Beat::Probe { .. })
                && resumed(last_tick, now, self.args.timing.heartbeat_interval)
            {
                beat = Beat::Idle { next: now.1 };
            }
            last_tick = now;
            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::ProbeNow => {
                    let token_ts = now_millis();
                    let frame = ClientFrame::Heartbeat { ts: token_ts };
                    if let Err(end) = send_client(&io.outgoing, &frame) {
                        break end;
                    }
                    let probe_limit = self
                        .args
                        .timing
                        .heartbeat_timeout
                        .min(self.args.timing.probe_timeout);
                    beat = Beat::Probe {
                        deadline: Instant::now() + probe_limit,
                        token_ts,
                    };
                }
                Wake::Incoming(item) => match item {
                    Some(Ok(Incoming::Preview(ticket))) => {
                        self.args.frames.release(ticket);
                        if matches!(beat, Beat::WaitAck { .. }) {
                            beat = Beat::Idle {
                                next: Instant::now() + self.args.timing.heartbeat_interval,
                            };
                        }
                    }
                    Some(Ok(Incoming::Wire(frame))) => {
                        if let Err(end) = self.on_frame(*frame, &mut view, pending, &mut beat) {
                            break end;
                        }
                    }
                    Some(Err(end)) => break end,
                    None => break SessionEnd::Lost("读通道已关闭".into()),
                },
                Wake::Rpc(None) => break SessionEnd::Cancelled,
                Wake::Rpc(Some(rpc)) => {
                    // 调用方已因超时放弃等待时跳过发送，避免断线积压的非幂等指令在重连后重复执行。
                    if rpc.reply_tx.is_closed() {
                        continue;
                    }
                    // 丢弃旧连接中滞留的命令，重连只补事件。
                    if rpc.session_epoch != self.session_seq {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(hub_id.clone())));
                        continue;
                    }
                    reap_abandoned(pending, &self.args.frames, &hub_id);
                    if pending.len() >= MAX_PENDING_RPCS {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Timeout("并发在途请求已达上限".into())));
                        continue;
                    }
                    let id = next_id;
                    next_id = next_id.saturating_add(1);
                    self.args.frames.command(&hub_id, id, &rpc.command);
                    let frame = ClientFrame::Request {
                        id,
                        command: rpc.command,
                    };
                    pending.insert(id, rpc.reply_tx);
                    if let Err(end) = send_client(&io.outgoing, &frame) {
                        break end;
                    }
                }
                Wake::Timer => match beat {
                    Beat::WaitAck { .. } | Beat::Probe { .. } => {
                        break SessionEnd::Lost("心跳超时".into());
                    }
                    Beat::Idle { .. } => {
                        reap_abandoned(pending, &self.args.frames, &hub_id);
                        let frame = ClientFrame::Heartbeat { ts: now_millis() };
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
        // 仅当连接稳定存活达到最小健康时长后才复位重连退避，避免握手后秒断陷入 200ms 自旋风暴。
        if connected_at.elapsed() >= self.args.timing.min_healthy_duration {
            self.attempt = 0;
            self.backoff = self.args.timing.backoff_initial;
            self.last_rewake = None;
        }
        end
    }

    fn on_frame(
        &mut self,
        frame: ServerFrame,
        view: &mut LiveView,
        pending: &mut Pending,
        beat: &mut Beat,
    ) -> Result<(), SessionEnd> {
        match frame {
            ServerFrame::HeartbeatAck { ts } => {
                let now = now_millis();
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
                    let failed = mapped.is_err();
                    if waiter.send(mapped).is_err() || failed {
                        self.args.frames.reject(self.hub_id(), id);
                    }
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
            ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
        // `seq == 0` 为工作区瞬态控制帧（后台任务变化、网页失败等），直接透传且不污染聊天续传游标。
        if envelope.seq == 0 {
            let _ = self.args.events_tx.send(crate::traits::HubEvent::Envelope {
                hub_id: self.hub_id().to_owned(),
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
            self.state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected { latest_seq, .. } = state {
                    *latest_seq = view.latest_seq;
                }
            });
        }
        let _ = self.args.events_tx.send(crate::traits::HubEvent::Envelope {
            hub_id: self.hub_id().to_owned(),
            envelope,
        });
    }

    fn publish_connected(&self, view: &LiveView) {
        self.publish(ConnectionState::Connected {
            server: view.server.clone(),
            latest_seq: view.latest_seq,
            latency_ms: view.latency_ms,
            via: view.via,
            link: view.link.clone(),
        });
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn resumed(last: (SystemTime, Instant), now: (SystemTime, Instant), interval: Duration) -> bool {
    now.0
        .duration_since(last.0)
        .is_ok_and(|wall| wall.saturating_sub(now.1.duration_since(last.1)) > interval)
}

/// 附着指令在发送时即预建帧槽。调用方超时退出后，RPC 和它的预留槽必须一起回收。
fn reap_abandoned(pending: &mut Pending, frames: &FrameSlots, hub: &str) {
    pending.retain(|&id, reply| {
        if reply.is_closed() {
            frames.reject(hub, id);
            return false;
        }
        true
    });
}

fn fail_pending(pending: Pending, hub_id: &str) {
    for (_, tx) in pending {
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

fn decode_server(bytes: &[u8]) -> Result<ServerFrame, SessionEnd> {
    serde_json::from_slice(bytes).map_err(|err| SessionEnd::Lost(format!("解码失败: {err}")))
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
