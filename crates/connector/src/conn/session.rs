//! 单次连接的建链、握手、视图切换、入站帧与事件去重处理。

use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, Reply,
    RpcResult, ServerFrame,
};

use tokio::sync::watch;
use tokio::time::Instant;

use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};

use super::beat::Beat;
use super::io::{ConnIo, IncomingItem, Pending, SendRpcError, send_rpc, settle_rpc_response};
use super::probe::connect_candidate;
use super::{
    ConnMachine, LAN_DEGRADE_COOLDOWN_MAX, MAX_CONSECUTIVE_REWAKES, SessionEnd, until_cancelled,
    wait_rewake,
};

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
    pub(super) lan_urls: Vec<String>,
}

pub(super) enum InboundEffect {
    None,
    Activity,
    HeartbeatAcked,
}

/// 校验握手 `Welcome` 携带的协议版本与本地 `PROTOCOL_VERSION` 严格一致。
pub(crate) fn verify_protocol_version(server_version: u16) -> Result<(), ErrorPayload> {
    if server_version == PROTOCOL_VERSION {
        return Ok(());
    }
    Err(ErrorPayload::new(
        ErrorCode::ProtocolMismatch,
        format!("协议版本不匹配（服务端 {server_version}，本地 {PROTOCOL_VERSION}）"),
    ))
}

/// 在已建链的 `ConnIo` 上发送 `Hello` 并等待 `Welcome`，返回初始视图、需对齐的游标与握手 RTT（毫秒）。
pub(super) async fn handshake_conn_io(
    io: &mut ConnIo,
    token: Option<String>,
    since_seq: Option<u64>,
    via: ConnectionVia,
    timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(LiveView, Option<u64>, u64), SessionEnd> {
    let hello = ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token,
        since_seq,
    };
    let sent_at = Instant::now();
    let deadline = sent_at + timeout;
    send_rpc(&io.outgoing, &hello, deadline).map_err(|err| match err {
        SendRpcError::Full => SessionEnd::Lost("发送队列已满".into()),
        SendRpcError::Fatal(end) => end,
    })?;
    tokio::select! {
        biased;
        _ = until_cancelled(cancel_rx) => Err(SessionEnd::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(SessionEnd::Lost("握手超时".into())),
        incoming = io.incoming.recv() => match incoming {
            Some(Ok(IncomingItem { frame, .. })) => match *frame {
                ServerFrame::Welcome {
                    protocol_version,
                    server,
                    latest_seq,
                    link,
                    lan_addrs,
                } => {
                    verify_protocol_version(protocol_version).map_err(SessionEnd::Rejected)?;
                    let aligned_last_seq = since_seq
                        .is_none_or(|seq| seq > latest_seq)
                        .then_some(latest_seq);
                    let rtt_ms = u64::try_from(sent_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let lan_urls = mesh_transport::filter_remote_lan_addrs(lan_addrs)
                        .into_iter()
                        .map(|addr| mesh_transport::lan_url(&addr))
                        .collect();
                    Ok((
                        LiveView {
                            server,
                            latest_seq,
                            latency_ms: None,
                            via,
                            link,
                            lan_urls,
                        },
                        aligned_last_seq,
                        rtt_ms,
                    ))
                }
                ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
                _ => Err(SessionEnd::Lost("握手响应无效".into())),
            },
            Some(Err(end)) => Err(end),
            None => Err(SessionEnd::Lost("读通道已关闭".into())),
        },
    }
}

impl ConnMachine {
    fn has_relay_fallback(&self) -> bool {
        self.args.config.network_mode == NetworkMode::Auto
            && self
                .args
                .config
                .relay_url
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    fn degrade_lan(&mut self) {
        let cooldown = next_lan_degrade_cooldown(
            self.args.timing.lan_degrade_cooldown,
            self.lan_degrade_failures,
        );
        self.lan_degrade_failures = self.lan_degrade_failures.saturating_add(1);
        self.lan_degraded_until = Some(Instant::now() + cooldown);
    }

    pub(super) fn consume_pending_net_wake(&mut self, now: Instant) -> bool {
        let next_seq = self.wake_rx.borrow_and_update().net_seq;
        if next_seq != self.seen_net_seq {
            self.seen_net_seq = next_seq;
            self.lan_degraded_until = None;
            self.lan_degrade_failures = 0;
            self.switchback.on_network_changed(now);
            return true;
        }
        false
    }

    pub(super) async fn run_session(&mut self) -> SessionEnd {
        self.consume_pending_net_wake(Instant::now());
        let args = self.replacement_args(self.args.timing.handshake_timeout, false);
        let rewake_at = self
            .last_rewake
            .map(|t| t + self.args.timing.rewake_debounce);
        let cancel = self.cancel_rx.clone();
        let result = tokio::select! {
            biased;
            _ = until_cancelled(&mut self.cancel_rx) => return SessionEnd::Cancelled,
            net = wait_rewake(&mut self.wake_rx, self.seen_net_seq, rewake_at), if self.consecutive_rewakes < MAX_CONSECUTIVE_REWAKES => {
                self.seen_net_seq = self.wake_rx.borrow().net_seq;
                return SessionEnd::Rewake(net);
            }
            res = connect_candidate(args, cancel) => res,
        };
        let mut ready = match result {
            Ok(ready) => ready,
            Err((end, via)) => {
                if via == Some(ConnectionVia::Lan) && matches!(end, SessionEnd::Lost(_)) {
                    self.degrade_lan();
                    if !self.fallback_used && self.has_relay_fallback() {
                        self.fallback_used = true;
                        return SessionEnd::FallbackRelay;
                    }
                }
                return end;
            }
        };
        self.consecutive_rewakes = 0;
        self.fallback_used = false;
        self.session_seq = self.session_seq.wrapping_add(1).max(1);
        let view = self.commit_welcome(
            None,
            ready.view,
            ready.aligned_last_seq,
            ready.base_name_rev,
        );
        let mut pending = Pending::new();
        let (end, via, elapsed) = self.steady(&mut ready.io, view, &mut pending).await;
        if via == ConnectionVia::Lan {
            if elapsed >= self.args.timing.min_healthy_duration {
                self.lan_degraded_until = None;
                self.lan_degrade_failures = 0;
            } else if matches!(end, SessionEnd::Lost(_)) {
                self.degrade_lan();
            }
        }
        ready.io.shutdown(&end, pending, self.hub_id()).await;
        end
    }

    pub(super) fn commit_welcome(
        &mut self,
        previous: Option<&LiveView>,
        mut view: LiveView,
        aligned: Option<u64>,
        base_name_rev: Option<u64>,
    ) -> LiveView {
        if let Some(seq) = aligned {
            self.set_cursor(seq);
        } else if let Some(old) = previous {
            view.latest_seq = old.latest_seq.max(view.latest_seq);
        }
        if let Some(old) = previous {
            if !self.record_hub_name_if_rev(&view.server.name, base_name_rev) {
                view.server.name = self
                    .current_hub_name()
                    .unwrap_or_else(|| old.server.name.clone());
            }
        } else {
            view.latency_ms = None;
            self.record_hub_name(&view.server.name);
        }
        self.record_hub_lan_urls(&view.lan_urls);
        self.bump_live_conn_gen();
        self.publish_connected(&view);
        view
    }

    pub(super) fn on_frame(
        &mut self,
        frame: ServerFrame,
        view: &mut LiveView,
        pending: &mut Pending,
        io: &ConnIo,
        beat: &mut Beat,
    ) -> Result<InboundEffect, SessionEnd> {
        match frame {
            ServerFrame::HeartbeatAck { ts, lan_addrs } => {
                let mut updated_lan = false;
                if !lan_addrs.is_empty() {
                    let fresh: Vec<String> = mesh_transport::filter_remote_lan_addrs(lan_addrs)
                        .into_iter()
                        .map(|addr| mesh_transport::lan_url(&addr))
                        .collect();
                    if !fresh.is_empty() {
                        if self.record_hub_lan_urls(&fresh) {
                            view.lan_urls = self.args.config.lan_urls.clone();
                        } else {
                            // 即使地址集合内容与本地一致（如 Hub 恢复原主 IP），仍清除降级冷却并触发即时探优。
                            self.lan_degraded_until = None;
                            self.lan_degrade_failures = 0;
                            self.lan_urls_updated = true;
                        }
                        updated_lan = true;
                    }
                }
                let matched_sent_at = match beat {
                    Beat::Pending(p) if ts == p.token_ts => {
                        Some(io.hb_sent_at(p.hb_seq).unwrap_or(p.sent_at))
                    }
                    _ => None,
                };
                if let Some(sent_at) = matched_sent_at {
                    view.latency_ms =
                        Some(u64::try_from(sent_at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    *beat = Beat::Idle(Instant::now() + self.args.timing.heartbeat_interval);
                    self.publish_connected(view);
                    return Ok(InboundEffect::HeartbeatAcked);
                }
                if updated_lan {
                    self.publish_connected(view);
                }
                Ok(InboundEffect::None)
            }
            ServerFrame::Response { id, result } => {
                if let RpcResult::Ok(ref reply) = result
                    && let Reply::HubSettings(ref settings) = **reply
                {
                    self.apply_settings_name(view, &settings.name);
                }
                settle_rpc_response(pending, id, result);
                Ok(InboundEffect::Activity)
            }
            ServerFrame::Event { envelope } => {
                self.on_event(envelope, view);
                Ok(InboundEffect::Activity)
            }
            ServerFrame::StreamResync { latest_seq } => {
                self.on_stream_resync(latest_seq, view);
                Ok(InboundEffect::Activity)
            }
            ServerFrame::Rejected { error } => Err(SessionEnd::from_rejection(error)),
            ServerFrame::Welcome { .. } => Ok(InboundEffect::None),
        }
    }

    fn apply_settings_name(&self, view: &mut LiveView, raw_name: &str) {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() || !self.is_current() {
            return;
        }
        self.record_hub_name(trimmed);
        if view.server.name != trimmed {
            view.server.name = trimmed.to_owned();
            self.state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected { server, .. } = state {
                    server.name = trimmed.to_owned();
                }
            });
        }
    }

    fn on_stream_resync(&mut self, latest_seq: u64, view: &mut LiveView) {
        if !self.is_current() {
            return;
        }
        // 真正的清库重置已在握手 Welcome 阶段通过 aligned_last_seq 回退游标；
        // 切链（如 Relay→LAN 回切）携带旧 since_seq 触发的滞后 StreamResync 严禁倒退 last_seq，
        // 否则会重放已消费事件并误触发通知引擎清库重置。
        if Some(latest_seq) < self.cursor {
            return;
        }
        let next_seq = latest_seq;
        self.set_cursor(next_seq);
        let next_view_seq = view.latest_seq.max(next_seq);
        if view.latest_seq != next_view_seq {
            view.latest_seq = next_view_seq;
            self.state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected {
                    latest_seq: state_seq,
                    ..
                } = state
                {
                    *state_seq = next_view_seq;
                }
            });
        }
        self.args.events_tx.send(
            self.args.conn_gen,
            crate::traits::HubEvent::StreamLagged {
                hub_id: self.hub_id().to_owned(),
                latest_seq: next_seq,
            },
        );
    }

    fn on_event(&mut self, envelope: EventEnvelope, view: &mut LiveView) {
        if !self.is_current() {
            return;
        }
        if envelope.seq == 0 {
            self.args.events_tx.send(
                self.args.conn_gen,
                crate::traits::HubEvent::Envelope {
                    hub_id: self.hub_id().to_owned(),
                    envelope,
                },
            );
            return;
        }
        if Some(envelope.seq) <= self.cursor {
            return;
        }
        self.set_cursor(envelope.seq);
        if envelope.seq > view.latest_seq {
            view.latest_seq = envelope.seq;
            self.state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected { latest_seq, .. } = state {
                    *latest_seq = view.latest_seq;
                }
            });
        }
        self.args.events_tx.send(
            self.args.conn_gen,
            crate::traits::HubEvent::Envelope {
                hub_id: self.hub_id().to_owned(),
                envelope,
            },
        );
    }

    pub(super) fn publish_connected(&self, view: &LiveView) {
        let mut server = view.server.clone();
        if let Some((_, latest_name)) = self
            .args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.hub_id())
        {
            server.name = latest_name.clone();
        }
        self.publish(ConnectionState::Connected {
            server: Box::new(server),
            latest_seq: view.latest_seq,
            latency_ms: view.latency_ms,
            via: view.via,
            link: view.link.clone(),
            conn_gen: self.live_conn_gen,
            lan_urls: self.args.config.lan_urls.clone(),
        });
    }
}

/// 按连续局域网快速失活次数计算指数退避降级冷却（上限 `LAN_DEGRADE_COOLDOWN_MAX`）。
fn next_lan_degrade_cooldown(base: Duration, failures: u32) -> Duration {
    let factor = 1u32 << failures.min(4);
    base.saturating_mul(factor).min(LAN_DEGRADE_COOLDOWN_MAX)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resilience_tests.rs"]
mod resilience_tests;
