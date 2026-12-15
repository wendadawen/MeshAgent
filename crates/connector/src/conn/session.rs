//! 单次连接的握手、心跳、RPC 与事件去重。

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::frames::FrameSlots;
use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, RpcResult,
    ServerFrame,
};
use mesh_transport::Channel;

use crate::traits::{ConnectionState, ConnectionVia, ConnectorError};

use super::io::{ConnIo, Incoming, MAX_PENDING_RPCS, OutboundHeartbeat, OutboundRpc, Pending};
use super::routes::{DialError, dial_candidates};
use super::{
    ConnMachine, MAX_CONSECUTIVE_REWAKES, PendingRpc, SessionEnd, until_cancelled, wait_rewake,
    wait_wake,
};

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
        expected_ts: i64,
        hb_seq: u64,
        sent_at: Instant,
        /// 若大消息写队列尚未轮到发送该心跳，允许顺延一次周期（底层仍有单帧 15s 超时兜底）。
        extended: bool,
    },
    /// 前后台切换、切网或系统休眠恢复后的主动探活：严格匹配单调标识，重复唤醒不延长截止时刻。
    Probe {
        deadline: Instant,
        token_ts: i64,
        sent_at: Instant,
    },
}

enum Wake {
    Cancel,
    ProbeNow,
    Incoming(Option<Result<Incoming, SessionEnd>>),
    Rpc(Option<PendingRpc>),
    Timer,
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
                self.consecutive_rewakes = 0;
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
        let allow_rewake = self.consecutive_rewakes < MAX_CONSECUTIVE_REWAKES;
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
            _ = wait_rewake(&mut wake_rx, rewake_ready_at), if allow_rewake => return Err(SessionEnd::Rewake),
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
        let allow_rewake = self.consecutive_rewakes < MAX_CONSECUTIVE_REWAKES;
        let since_seq = self.synced.then_some(self.last_seq);
        let hello = ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: self.args.config.token.clone(),
            since_seq,
        };
        let deadline = Instant::now() + self.args.timing.handshake_timeout;
        send_rpc(&io.outgoing, &hello, deadline)?;
        let mut cancel_rx = self.cancel_rx.clone();
        tokio::select! {
            biased;
            _ = until_cancelled(&mut cancel_rx) => Err(SessionEnd::Cancelled),
            _ = wait_rewake(&mut self.wake_rx, rewake_ready_at), if allow_rewake => Err(SessionEnd::Rewake),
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
        // 排空拨号/握手期间残留的旧唤醒代际，杜绝建连第 0ms 误触发主动探活。
        let _ = self.wake_rx.borrow_and_update();
        let connected_at = Instant::now();
        let mut next_id = 1u64;
        let mut last_hb_ts = 0i64;
        let mut next_hb_seq = 0u64;
        let mut beat = Beat::Idle {
            next: Instant::now(),
        };
        let mut cancel_rx = self.cancel_rx.clone();
        let hub_id = self.hub_id().to_owned();
        let mut last_tick = (SystemTime::now(), Instant::now());
        let probe_limit = self
            .args
            .timing
            .heartbeat_timeout
            .min(self.args.timing.probe_timeout);

        let end = loop {
            let deadline = match beat {
                Beat::Idle { next } => next,
                Beat::WaitAck { deadline, .. } | Beat::Probe { deadline, .. } => deadline,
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
            // 系统休眠期间单调时钟停摆而壁钟继续前进：醒来时优先转入主动 Probe，避免误判心跳超时。
            let now = (SystemTime::now(), Instant::now());
            let woke_from_sleep = !matches!(
                wake,
                Wake::Cancel | Wake::Rpc(None) | Wake::Incoming(None | Some(Err(_)))
            ) && resumed(last_tick, now, self.args.timing.heartbeat_interval);
            last_tick = now;
            if woke_from_sleep && !matches!(beat, Beat::Probe { .. }) {
                let (token_ts, hb_seq) = next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                if let Err(end) = send_heartbeat(&io.heartbeat_tx, token_ts, hb_seq) {
                    break end;
                }
                beat = Beat::Probe {
                    deadline: now.1 + probe_limit,
                    token_ts,
                    sent_at: now.1,
                };
                if matches!(wake, Wake::Timer | Wake::ProbeNow) {
                    continue;
                }
            }

            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::ProbeNow => {
                    // 合并同一轮主动探活内的重复唤醒，绝不无限延长原截止时刻或冲掉在途探活标识。
                    if matches!(beat, Beat::Probe { .. }) {
                        continue;
                    }
                    let (token_ts, hb_seq) = next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                    if let Err(end) = send_heartbeat(&io.heartbeat_tx, token_ts, hb_seq) {
                        break end;
                    }
                    let sent_at = Instant::now();
                    let next_deadline = match beat {
                        Beat::WaitAck { deadline, .. } => deadline.min(sent_at + probe_limit),
                        _ => sent_at + probe_limit,
                    };
                    beat = Beat::Probe {
                        deadline: next_deadline,
                        token_ts,
                        sent_at,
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
                    if rpc.reply_tx.is_closed() || Instant::now() >= rpc.deadline {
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
                    if let Err(end) = send_rpc(&io.outgoing, &frame, rpc.deadline) {
                        break end;
                    }
                }
                Wake::Timer => match beat {
                    Beat::WaitAck {
                        expected_ts,
                        hb_seq,
                        sent_at,
                        extended: false,
                        ..
                    } if io.sent_hb_seq() < hb_seq => {
                        // 正在传输大帧导致心跳尚未真正写出：最多顺延一轮（底层单帧 15s 超时独立兜底）。
                        beat = Beat::WaitAck {
                            deadline: Instant::now() + self.args.timing.heartbeat_timeout,
                            expected_ts,
                            hb_seq,
                            sent_at,
                            extended: true,
                        };
                    }
                    Beat::WaitAck { .. } | Beat::Probe { .. } => {
                        break SessionEnd::Lost("心跳超时".into());
                    }
                    Beat::Idle { .. } => {
                        reap_abandoned(pending, &self.args.frames, &hub_id);
                        let (expected_ts, hb_seq) =
                            next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                        if let Err(end) = send_heartbeat(&io.heartbeat_tx, expected_ts, hb_seq) {
                            break end;
                        }
                        let sent_at = Instant::now();
                        beat = Beat::WaitAck {
                            deadline: sent_at + self.args.timing.heartbeat_timeout,
                            expected_ts,
                            hb_seq,
                            sent_at,
                            extended: false,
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
            self.consecutive_rewakes = 0;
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
                let matched_sent_at = match beat {
                    Beat::WaitAck {
                        expected_ts,
                        sent_at,
                        ..
                    } if ts == *expected_ts => Some(*sent_at),
                    Beat::Probe {
                        token_ts, sent_at, ..
                    } if ts == *token_ts => Some(*sent_at),
                    _ => None,
                };
                if let Some(sent_at) = matched_sent_at {
                    view.latency_ms =
                        Some(u64::try_from(sent_at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    *beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                    self.publish_connected(view);
                }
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

fn next_hb_token(last_ts: &mut i64, seq: &mut u64) -> (i64, u64) {
    let ts = now_millis().max(last_ts.saturating_add(1));
    *last_ts = ts;
    *seq = seq.saturating_add(1);
    (ts, *seq)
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

fn send_heartbeat(
    tx: &mpsc::Sender<OutboundHeartbeat>,
    ts: i64,
    seq: u64,
) -> Result<(), SessionEnd> {
    let payload = serde_json::to_vec(&ClientFrame::Heartbeat { ts })
        .map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    tx.try_send(OutboundHeartbeat { seq, payload })
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => {
                SessionEnd::Lost("心跳发送队列已满，链路疑似失活".into())
            }
            mpsc::error::TrySendError::Closed(_) => SessionEnd::Lost("发送通道已关闭".into()),
        })
}

fn send_rpc(
    tx: &mpsc::Sender<OutboundRpc>,
    frame: &ClientFrame,
    deadline: Instant,
) -> Result<(), SessionEnd> {
    let payload =
        serde_json::to_vec(frame).map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    tx.try_send(OutboundRpc { payload, deadline })
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => {
                SessionEnd::Lost("发送队列已满，链路疑似失活".into())
            }
            mpsc::error::TrySendError::Closed(_) => SessionEnd::Lost("发送通道已关闭".into()),
        })
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
