//! 单次连接的握手、心跳、RPC 与事件去重。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use mesh_protocol::{ClientFrame, EventEnvelope, PROTOCOL_VERSION, RpcResult, ServerFrame};
use mesh_transport::{Channel, Endpoint, TransportError};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::traits::{ConnectionState, ConnectorError};

use super::{LinkMachine, PendingRpc, SessionEnd, until_cancelled};

struct LiveView {
    server: mesh_protocol::ServerInfo,
    latest_seq: u64,
    latency_ms: Option<u64>,
}

enum Beat {
    Idle { next: Instant },
    WaitAck { deadline: Instant },
}

enum Wake {
    Cancel,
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
        let (in_tx, incoming) = mpsc::channel(32);
        let (outgoing, mut out_rx) = mpsc::channel::<Vec<u8>>(32);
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

impl LinkMachine {
    pub(super) async fn run_session(&mut self) -> SessionEnd {
        let channel = match self.open_channel().await {
            Ok(channel) => channel,
            Err(end) => return end,
        };
        let mut io = ConnIo::start(channel);
        let end = self.drive(&mut io).await;
        io.shutdown().await;
        end
    }

    async fn open_channel(&self) -> Result<Box<dyn Channel>, SessionEnd> {
        if self.args.config.lan_urls.is_empty() {
            return Err(SessionEnd::Lost("没有可用的局域网地址".into()));
        }
        let mut last_error = String::from("连接失败");
        for url in &self.args.config.lan_urls {
            match self
                .args
                .transport
                .connect(&Endpoint::LanWs { url: url.clone() })
                .await
            {
                Ok(channel) => return Ok(channel),
                Err(err) => last_error = err.to_string(),
            }
        }
        Err(SessionEnd::Lost(last_error))
    }

    async fn drive(&mut self, io: &mut ConnIo) -> SessionEnd {
        let view = match self.handshake(io).await {
            Ok(view) => view,
            Err(end) => return end,
        };
        self.publish_connected(&view);
        self.steady(io, view).await
    }

    async fn handshake(&mut self, io: &mut ConnIo) -> Result<LiveView, SessionEnd> {
        let since_seq = if self.synced {
            Some(self.last_seq)
        } else {
            None
        };
        let hello = ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: self.args.config.token.clone(),
            since_seq,
        };
        send_client(&io.outgoing, &hello).await?;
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
                Wake::Timer => return Err(SessionEnd::Lost("握手超时".into())),
                Wake::Rpc(_) => {}
                Wake::Incoming(Some(Ok(Some(bytes)))) => {
                    let frame = decode_server(&bytes)?;
                    match frame {
                        ServerFrame::Welcome {
                            server, latest_seq, ..
                        } => {
                            // 首次连接不拉历史，把游标对齐到 Welcome；重连则等补齐事件推进游标。
                            if since_seq.is_none() {
                                self.last_seq = latest_seq;
                            }
                            self.synced = true;
                            self.attempt = 0;
                            self.backoff = self.args.timing.backoff_initial;
                            return Ok(LiveView {
                                server,
                                latest_seq,
                                latency_ms: None,
                            });
                        }
                        ServerFrame::AuthError { message } => {
                            return Err(SessionEnd::Auth(message));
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
        let host_id = self.args.config.host_id.clone();
        let end = loop {
            let deadline = match beat {
                Beat::Idle { next } => next,
                Beat::WaitAck { deadline } => deadline,
            };
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
                rpc = self.rpc_rx.recv() => Wake::Rpc(rpc),
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
            };
            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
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
                    let id = next_id;
                    next_id = next_id.saturating_add(1);
                    let frame = ClientFrame::Request {
                        id,
                        command: rpc.command,
                    };
                    if let Err(end) = send_client(&io.outgoing, &frame).await {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(host_id.clone())));
                        break end;
                    }
                    pending.insert(id, rpc.reply_tx);
                }
                Wake::Timer => match beat {
                    Beat::WaitAck { .. } => break SessionEnd::Lost("心跳超时".into()),
                    Beat::Idle { .. } => {
                        let frame = ClientFrame::Heartbeat {
                            ts: chrono::Utc::now().timestamp_millis(),
                        };
                        if let Err(end) = send_client(&io.outgoing, &frame).await {
                            break end;
                        }
                        beat = Beat::WaitAck {
                            deadline: Instant::now() + self.args.timing.heartbeat_timeout,
                        };
                    }
                },
            }
        };
        fail_pending(&mut pending, &host_id);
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
                if matches!(beat, Beat::WaitAck { .. }) {
                    *beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                self.publish_connected(view);
                Ok(())
            }
            ServerFrame::Response { id, result } => {
                if let Some(waiter) = pending.remove(&id) {
                    let mapped = match result {
                        RpcResult::Ok(reply) => Ok(*reply),
                        RpcResult::Err(err) => Err(ConnectorError::Remote {
                            code: err.code,
                            message: err.message,
                        }),
                    };
                    let _ = waiter.send(mapped);
                }
                Ok(())
            }
            ServerFrame::Event { envelope } => {
                self.on_event(envelope, view);
                Ok(())
            }
            ServerFrame::AuthError { message } => Err(SessionEnd::Auth(message)),
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
        if envelope.seq <= self.last_seq {
            return;
        }
        self.last_seq = envelope.seq;
        self.synced = true;
        if envelope.seq > view.latest_seq {
            view.latest_seq = envelope.seq;
            // 仅静默刷新本地连接快照中的游标，避免流式吐字时向前端高频广播 StateChanged。
            self.state_tx.send_modify(|state| {
                if let ConnectionState::Connected { latest_seq, .. } = state {
                    *latest_seq = view.latest_seq;
                }
            });
        }
        let _ = self
            .args
            .events_tx
            .send(crate::traits::HostEvent::Envelope {
                host_id: self.args.config.host_id.clone(),
                envelope,
            });
    }

    fn publish_connected(&self, view: &LiveView) {
        self.publish(ConnectionState::Connected {
            server: view.server.clone(),
            latest_seq: view.latest_seq,
            latency_ms: view.latency_ms,
        });
    }
}

fn fail_pending(
    pending: &mut HashMap<
        u64,
        tokio::sync::oneshot::Sender<Result<mesh_protocol::Reply, ConnectorError>>,
    >,
    host_id: &str,
) {
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(ConnectorError::Disconnected(host_id.to_owned())));
    }
}

async fn send_client(tx: &mpsc::Sender<Vec<u8>>, frame: &ClientFrame) -> Result<(), SessionEnd> {
    let bytes =
        serde_json::to_vec(frame).map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    tx.send(bytes)
        .await
        .map_err(|_| SessionEnd::Lost("发送通道已关闭".into()))
}

fn decode_server(bytes: &[u8]) -> Result<ServerFrame, SessionEnd> {
    serde_json::from_slice(bytes).map_err(|err| SessionEnd::Lost(format!("解码失败: {err}")))
}
