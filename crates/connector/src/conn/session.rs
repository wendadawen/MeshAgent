//! 单次连接的建链、握手、视图切换、入站帧与事件去重处理。

use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, PROTOCOL_VERSION, Reply,
    RpcResult, ServerFrame,
};
use mesh_transport::Channel;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};

use super::beat::Beat;
use super::io::{ConnIo, IncomingItem, Pending, SendRpcError, send_rpc, settle_rpc_response};
use super::routes::{DialError, dial_candidates_with_head_start};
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
        let (channel, via) = match self.open_channel().await {
            Ok(pair) => pair,
            Err(end) => return end,
        };
        let peer_lan_url = (via == ConnectionVia::Lan)
            .then(|| mesh_transport::normalize_remote_lan_ws_url(&channel.peer_label()))
            .flatten();
        let mut io = ConnIo::start(channel);
        let mut pending = Pending::new();
        let end = match self.handshake(&mut io, via, peer_lan_url).await {
            Ok(view) => {
                self.consecutive_rewakes = 0;
                self.fallback_used = false;
                self.session_seq = self.session_seq.wrapping_add(1).max(1);
                self.bump_live_conn_gen();
                self.publish_connected(&view);
                let (end, final_via, elapsed) = self.steady(&mut io, view, &mut pending).await;
                if final_via == ConnectionVia::Lan {
                    if elapsed >= self.args.timing.min_healthy_duration {
                        self.lan_degraded_until = None;
                        self.lan_degrade_failures = 0;
                    } else if matches!(end, SessionEnd::Lost(_)) {
                        self.degrade_lan();
                    }
                }
                end
            }
            Err(end) => {
                if via == ConnectionVia::Lan && matches!(end, SessionEnd::Lost(_)) {
                    self.degrade_lan();
                    if !self.fallback_used && self.has_relay_fallback() {
                        self.fallback_used = true;
                        io.shutdown(&end, pending, self.hub_id()).await;
                        return SessionEnd::FallbackRelay;
                    }
                }
                end
            }
        };
        io.shutdown(&end, pending, self.hub_id()).await;
        end
    }

    async fn open_channel(&mut self) -> Result<(Box<dyn Channel>, ConnectionVia), SessionEnd> {
        self.consume_pending_net_wake(Instant::now());
        let rewake_ready_at = self
            .last_rewake
            .map(|t| t + self.args.timing.rewake_debounce);
        let allow_rewake = self.consecutive_rewakes < MAX_CONSECUTIVE_REWAKES;
        let prefer_relay = self
            .lan_degraded_until
            .is_some_and(|until| Instant::now() < until);
        let mut cancel_rx = self.cancel_rx.clone();
        let mut wake_rx = self.wake_rx.clone();
        let seen_net = self.seen_net_seq;
        let dial = dial_candidates_with_head_start(
            &self.args.dialer,
            &self.args.config,
            self.args.timing.handshake_timeout,
            self.args.timing.lan_head_start,
            prefer_relay,
            Some(&self.cancel_rx),
        );
        let res = tokio::select! {
            biased;
            _ = until_cancelled(&mut cancel_rx) => return Err(SessionEnd::Cancelled),
            net = wait_rewake(&mut wake_rx, seen_net, rewake_ready_at), if allow_rewake => {
                self.seen_net_seq = wake_rx.borrow().net_seq;
                return Err(SessionEnd::Rewake(net));
            }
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
            DialError::Transient(msg) | DialError::Timeout(msg) => SessionEnd::Lost(msg),
        })
    }

    async fn handshake(
        &mut self,
        io: &mut ConnIo,
        via: ConnectionVia,
        peer_lan_url: Option<String>,
    ) -> Result<LiveView, SessionEnd> {
        let rewake_ready_at = self
            .last_rewake
            .map(|t| t + self.args.timing.rewake_debounce);
        let allow_rewake = self.consecutive_rewakes < MAX_CONSECUTIVE_REWAKES;
        let since_seq = self.synced.then_some(self.last_seq);
        let mut cancel_rx = self.cancel_rx.clone();
        let seen_net = self.seen_net_seq;
        let (view, aligned_last_seq, _) = tokio::select! {
            biased;
            net = wait_rewake(&mut self.wake_rx, seen_net, rewake_ready_at), if allow_rewake => {
                self.seen_net_seq = self.wake_rx.borrow().net_seq;
                return Err(SessionEnd::Rewake(net));
            }
            res = handshake_conn_io(
                io,
                self.args.config.token.clone(),
                since_seq,
                via,
                self.args.timing.handshake_timeout,
                &mut cancel_rx,
            ) => res?,
        };
        // 首次连接或 Hub 清库重建导致本地游标大于服务端最新序号时，对齐到 Welcome 序号。
        if let Some(seq) = aligned_last_seq {
            self.last_seq = seq;
        }
        self.synced = true;
        self.save_cursor();
        self.record_hub_name(&view.server.name);
        let mut fresh_lan = view.lan_urls.clone();
        if let Some(url) = peer_lan_url {
            fresh_lan.insert(0, url);
        }
        self.record_hub_lan_urls(&fresh_lan);
        Ok(view)
    }

    pub(super) fn apply_swapped_view(
        &mut self,
        view: &mut LiveView,
        next: LiveView,
        aligned_last_seq: Option<u64>,
        base_name_rev: Option<u64>,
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
        let prev_name = view.server.name.clone();
        let name_updated = self.record_hub_name_if_rev(&next.server.name, base_name_rev);
        self.record_hub_lan_urls(&next.lan_urls);
        view.server = next.server;
        if !name_updated {
            view.server.name = self.current_hub_name().unwrap_or(prev_name);
        }
        view.latency_ms = next.latency_ms;
        view.via = next.via;
        view.link = next.link;
        view.lan_urls = next.lan_urls;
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
        if self.synced && latest_seq < self.last_seq {
            return;
        }
        let next_seq = self.last_seq.max(latest_seq);
        self.last_seq = next_seq;
        self.synced = true;
        self.save_cursor();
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
