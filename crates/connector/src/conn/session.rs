//! 单次连接的建链、握手、视图切换、入站帧与事件去重处理。

use std::sync::Arc;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, RpcResult,
    ServerFrame,
};
use mesh_transport::Channel;
use tokio::time::Instant;

use crate::traits::{ConnectionState, ConnectionVia, ConnectorError, NetworkMode};

use super::beat::{Beat, disarm_probe_race, send_rpc};
use super::io::{ConnIo, Incoming, IncomingItem, Pending};
use super::probe::ReplacementTask;
use super::routes::{DialError, dial_candidates};
use super::{ConnMachine, MAX_CONSECUTIVE_REWAKES, SessionEnd, until_cancelled, wait_rewake};

impl SessionEnd {
    /// 仅服务端瞬态拒绝沿用断线退避；凭证、配对和协议错误必须等用户处理。
    pub(super) fn from_rejection(error: ErrorPayload) -> Self {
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

pub(super) struct LiveView {
    pub(super) server: mesh_protocol::ServerInfo,
    pub(super) latest_seq: u64,
    pub(super) latency_ms: Option<u64>,
    pub(super) via: ConnectionVia,
    pub(super) link: Option<LinkInfo>,
}

pub(super) struct InboundContext<'a> {
    pub(super) io: &'a ConnIo,
    pub(super) beat: &'a mut Beat,
    pub(super) replacement: &'a mut Option<ReplacementTask>,
    pub(super) received_at: Instant,
    pub(super) allow_disarm: bool,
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
                let frame_gen = self.args.frames.activate_conn(self.hub_id());
                io.activate_frames(frame_gen);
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
                    NetworkMode::RelayOnly => "仅中继模式未配置中继地址，请切回自动或配置中继",
                    NetworkMode::LanOnly => "仅局域网模式没有可用地址，请切回自动或重新配对",
                    NetworkMode::Auto => "没有可用的局域网或中继地址",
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
                Some(Ok(IncomingItem { kind: Incoming::Wire(frame), .. })) => match *frame {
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
                Some(Ok(IncomingItem { kind: Incoming::Preview(_), .. })) => Err(SessionEnd::Lost("握手响应无效".into())),
                Some(Err(end)) => Err(end),
                None => Err(SessionEnd::Lost("读通道已关闭".into())),
            },
        }
    }

    pub(super) fn apply_swapped_view(
        &mut self,
        view: &mut LiveView,
        next: LiveView,
        aligned_last_seq: Option<u64>,
    ) {
        if let Some(seq) = aligned_last_seq
            && (!self.synced || seq < self.last_seq)
        {
            self.last_seq = seq;
            self.synced = true;
            self.save_cursor();
            view.latest_seq = seq;
        } else {
            view.latest_seq = view.latest_seq.max(next.latest_seq);
        }
        view.server = next.server;
        view.latency_ms = next.latency_ms;
        view.via = next.via;
        view.link = next.link;
    }

    pub(super) fn on_frame(
        &mut self,
        frame: ServerFrame,
        view: &mut LiveView,
        pending: &mut Pending,
        ctx: InboundContext<'_>,
    ) -> Result<(), SessionEnd> {
        match frame {
            ServerFrame::HeartbeatAck { ts } => {
                let matched_sent_at = match ctx.beat {
                    Beat::WaitAck {
                        expected_ts,
                        hb_seq,
                        sent_at,
                        ..
                    } if ts == *expected_ts => Some(ctx.io.hb_sent_at(*hb_seq).unwrap_or(*sent_at)),
                    Beat::Probe {
                        token_ts,
                        hb_seq,
                        sent_at,
                        ..
                    } if ts == *token_ts => Some(ctx.io.hb_sent_at(*hb_seq).unwrap_or(*sent_at)),
                    _ => None,
                };
                if let Some(sent_at) = matched_sent_at {
                    *ctx.replacement = None;
                    view.latency_ms =
                        Some(u64::try_from(sent_at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    *ctx.beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                    self.publish_connected(view);
                }
                Ok(())
            }
            ServerFrame::Response { id, result } => {
                disarm_probe_race(ctx.beat, ctx.replacement, ctx.received_at, ctx.allow_disarm);
                if ctx.allow_disarm && matches!(ctx.beat, Beat::WaitAck { .. }) {
                    *ctx.beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                if let Some(waiter) = pending.remove(&id) {
                    let mapped = match result {
                        RpcResult::Ok(reply) => Ok(*reply),
                        RpcResult::Err(err) => Err(ConnectorError::Remote(err)),
                    };
                    let failed = mapped.is_err();
                    if waiter.reply_tx.send(mapped).is_err() || failed {
                        self.args.frames.reject(self.hub_id(), id);
                    }
                }
                Ok(())
            }
            ServerFrame::Event { envelope } => {
                disarm_probe_race(ctx.beat, ctx.replacement, ctx.received_at, ctx.allow_disarm);
                if ctx.allow_disarm && matches!(ctx.beat, Beat::WaitAck { .. }) {
                    *ctx.beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                self.on_event(envelope, view);
                Ok(())
            }
            ServerFrame::StreamResync { latest_seq } => {
                disarm_probe_race(ctx.beat, ctx.replacement, ctx.received_at, ctx.allow_disarm);
                if ctx.allow_disarm && matches!(ctx.beat, Beat::WaitAck { .. }) {
                    *ctx.beat = Beat::Idle {
                        next: Instant::now() + self.args.timing.heartbeat_interval,
                    };
                }
                self.on_stream_resync(latest_seq, view);
                Ok(())
            }
            ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
            ServerFrame::Welcome { .. } => Ok(()),
        }
    }

    fn on_stream_resync(&mut self, latest_seq: u64, view: &mut LiveView) {
        self.last_seq = latest_seq;
        self.synced = true;
        self.save_cursor();
        if view.latest_seq != latest_seq {
            view.latest_seq = latest_seq;
            self.state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected {
                    latest_seq: state_seq,
                    ..
                } = state
                {
                    *state_seq = latest_seq;
                }
            });
        }
        let _ = self
            .args
            .events_tx
            .send(crate::traits::HubEvent::StreamLagged {
                hub_id: self.hub_id().to_owned(),
                latest_seq,
            });
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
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

    pub(super) fn publish_connected(&self, view: &LiveView) {
        self.publish(ConnectionState::Connected {
            server: view.server.clone(),
            latest_seq: view.latest_seq,
            latency_ms: view.latency_ms,
            via: view.via,
            link: view.link.clone(),
        });
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resilience_tests.rs"]
mod resilience_tests;
