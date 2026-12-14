//! 单次连接的握手、心跳、RPC 与事件去重。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, RpcResult,
    ServerFrame,
};
use mesh_transport::{Channel, TransportError};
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
            | ErrorCode::SessionBusy => Self::Lost(error.detail),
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

enum Wake {
    Cancel,
    ProbeNow,
    Incoming(Option<Result<Option<Vec<u8>>, TransportError>>),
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
    incoming: mpsc::Receiver<Result<Option<Vec<u8>>, TransportError>>,
    outgoing: mpsc::Sender<Vec<u8>>,
    tasks: Option<ConnTasks>,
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
        let mut io = ConnIo::start(channel);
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
                Some(Ok(Some(bytes))) => match decode_server(&bytes)? {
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
                Some(Ok(None)) => Err(SessionEnd::Lost("握手时连接关闭".into())),
                Some(Err(err)) => Err(SessionEnd::Lost(err.to_string())),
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
                        .min(Duration::from_secs(5));
                    beat = Beat::Probe {
                        deadline: Instant::now() + probe_limit,
                        token_ts,
                    };
                }
                Wake::Incoming(item) => match item {
                    Some(Ok(Some(bytes))) => {
                        if let Err(end) = self.on_frame(&bytes, &mut view, pending, &mut beat) {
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
                    // 丢弃旧连接中滞留的命令，重连只补事件。
                    if rpc.session_epoch != self.session_seq {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(hub_id.clone())));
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
                        pending.retain(|_, tx| !tx.is_closed());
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
        bytes: &[u8],
        view: &mut LiveView,
        pending: &mut Pending,
        beat: &mut Beat,
    ) -> Result<(), SessionEnd> {
        match decode_server(bytes)? {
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
            ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
        // `seq == 0` 为工作区瞬态流式帧（后台任务变化、CDP 画面），直接透传且不污染聊天续传游标。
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
mod tests {
    use super::*;

    #[test]
    fn normal_idle_wait_does_not_trigger_a_second_heartbeat() {
        let start = (SystemTime::now(), Instant::now());
        let interval = Duration::from_secs(15);
        let elapsed = interval + Duration::from_millis(2);
        let idle = (start.0 + elapsed, start.1 + elapsed);
        assert!(!resumed(start, idle, interval));
        assert!(resumed(start, (idle.0 + elapsed, idle.1), interval));
        assert!(!resumed(idle, start, interval));
    }

    #[tokio::test]
    async fn lost_session_discards_writer_backlog_instead_of_draining_it() {
        let (_, incoming) = mpsc::channel(1);
        let (outgoing, mut queue) = mpsc::channel(2);
        let (sent, mut received) = mpsc::channel(2);
        let writer = tokio::spawn(async move {
            while let Some(item) = queue.recv().await {
                let _ = sent.send(item).await;
            }
        });
        let io = ConnIo {
            incoming,
            outgoing,
            tasks: Some(ConnTasks {
                reader: tokio::spawn(std::future::pending()),
                writer,
            }),
        };
        let (reply, result) = oneshot::channel();
        let pending = Pending::from([(1, reply)]);
        assert!(io.outgoing.try_send(vec![1]).is_ok());
        let end = SessionEnd::Lost("断线".into());
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(biased; io.shutdown(&end, pending, "h"), async {
                assert!(matches!(result.await, Ok(Err(ConnectorError::Disconnected(_)))));
                assert!(received.is_closed(), "结算 RPC 前必须已经销毁写任务");
                assert_eq!(received.recv().await, None, "异常断连不能排空旧队列");
            });
        })
        .await
        .expect("写任务未按时退出");
    }
}
