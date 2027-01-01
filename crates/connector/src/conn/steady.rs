//! 稳态事件循环：心跳保活、唤醒竞速替换、在途请求静默探活与中继→局域网回切。

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use mesh_protocol::{ClientFrame, ErrorPayload};
use tokio::time::Instant;

use crate::traits::{ConnectionVia, ConnectorError, NetworkMode};

use super::beat::{
    Beat, BeatSpec, ProbeState, advance_beat_on_timeout, next_inflight_check_at,
    next_timer_deadline, resumed,
};
use super::io::{
    ConnIo, IncomingItem, MAX_PENDING_RPCS, OutboundRpc, Pending, PendingWaiter, SendRpcError,
    encode_client_frame, reap_abandoned, try_reserve_rpc,
};
use super::probe::{
    DrainContext, ReadyConn, ReplacementArgs, ReplacementErr, retire_dead_conn,
    spawn_drain_healthy_conn, spawn_replacement, wait_replacement,
};
use super::routes::{allows_lan_discovery, build_lan_endpoints};
use super::session::{InboundEffect, LiveView};
use super::{ConnMachine, PendingRpc, SessionEnd, until_cancelled, wait_wake};

enum Wake {
    Cancel,
    ProbeNow {
        network_changed: bool,
    },
    Cutover {
        switchback: bool,
        res: Result<ReadyConn, ReplacementErr>,
    },
    DrainReaped,
    Incoming(Option<Result<IncomingItem, SessionEnd>>),
    Rpc(Option<PendingRpc>),
    Timer,
}

impl ConnMachine {
    pub(super) async fn steady(
        &mut self,
        io: &mut ConnIo,
        mut view: LiveView,
        pending: &mut Pending,
        continuation: Option<super::probe::ReplacementTask>,
    ) -> (SessionEnd, ConnectionVia, bool) {
        // 消费拨号/握手期间的挂起切网信号：若有切网则清降级冷却并在进入中继态时立即触发直连探优。
        let mut connected_at = Instant::now();
        let net_changed_during_dial = self.consume_pending_net_wake(connected_at);
        if view.via == ConnectionVia::Relay {
            self.switchback
                .on_entered_relay(connected_at, &self.args.timing);
            if std::mem::take(&mut self.lan_urls_updated) || net_changed_during_dial {
                self.switchback.on_lan_urls_updated(connected_at);
            }
        } else {
            self.lan_urls_updated = false;
            self.switchback.on_entered_lan();
        }
        let mut next_id = 1u64;
        let mut last_inbound_at = None;
        let mut last_inflight_probe_at: Option<Instant> = None;
        let mut probe = ProbeState::new(connected_at);
        probe.replacement = continuation;
        let mut cancel_rx = self.cancel_rx.clone();
        let hub_id = self.hub_id().to_owned();
        let mut last_tick = (SystemTime::now(), connected_at);
        let probe_limit = self
            .args
            .timing
            .heartbeat_timeout
            .min(self.args.timing.probe_timeout);

        let end = loop {
            let inbound = last_inbound_at.unwrap_or(connected_at);
            let effective_inbound_at = io.last_read_progress().map_or(inbound, |r| r.max(inbound));
            let inflight_at = next_inflight_check_at(
                pending,
                &probe.beat,
                effective_inbound_at,
                last_inflight_probe_at,
                &self.args.timing,
            );
            let has_lan = !build_lan_endpoints(&self.args.config).is_empty()
                || allows_lan_discovery(&self.args.config);
            let can_switchback = view.via == ConnectionVia::Relay
                && self.args.config.network_mode == NetworkMode::Auto
                && has_lan
                && probe.replacement.is_none()
                && !probe.beat.is_probe();
            let switchback_at = can_switchback.then(|| self.switchback.next_due()).flatten();
            let deadline = next_timer_deadline(&probe.beat, inflight_at, switchback_at);

            let switchback = probe
                .replacement
                .as_ref()
                .is_some_and(|task| task.switchback);
            let seen_net = self.seen_net_seq;
            // 控制面优先于高频入站流，防止持续推流饿死心跳与打断指令。
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                network_changed = wait_wake(&mut self.wake_rx, seen_net) => {
                    self.seen_net_seq = self.wake_rx.borrow().net_seq;
                    Wake::ProbeNow { network_changed }
                }
                res = wait_replacement(&mut probe.replacement) => Wake::Cutover { switchback, res },
                Some(_) = self.drain_tasks.join_next(), if !self.drain_tasks.is_empty() => Wake::DrainReaped,
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                // 唤醒后先确认新鲜下行或完成交接，尚未发送的操作留在原有有界队列里。
                rpc = self.rpc_rx.recv(), if !probe.waiting_for_route() => Wake::Rpc(rpc),
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
            };
            // 系统休眠期间单调时钟停摆而壁钟继续前进：醒来时无条件重发探活并刷新截止与竞速。
            let now = (SystemTime::now(), Instant::now());
            let woke_from_sleep = !matches!(
                wake,
                Wake::Cancel
                    | Wake::Cutover { res: Ok(_), .. }
                    | Wake::Cutover {
                        switchback: false,
                        res: Err(ReplacementErr::Rejected(_)),
                    }
                    | Wake::Rpc(None)
                    | Wake::Incoming(None | Some(Err(_)))
            ) && resumed(last_tick, now, self.args.timing.heartbeat_interval);
            last_tick = now;
            if woke_from_sleep {
                self.switchback.on_wake(now.1);
                if let Err(end) = probe.enter_wake_probe(
                    io,
                    now.1,
                    probe_limit,
                    self.args.timing.probe_race_delay,
                    true,
                ) {
                    break end;
                }
                if matches!(
                    wake,
                    Wake::Timer
                        | Wake::ProbeNow { .. }
                        | Wake::DrainReaped
                        | Wake::Cutover { res: Err(_), .. }
                ) {
                    if matches!(
                        wake,
                        Wake::ProbeNow {
                            network_changed: true
                        }
                    ) {
                        self.switchback.on_network_changed(now.1);
                    }
                    continue;
                }
            }

            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::DrainReaped => {}
                Wake::ProbeNow { network_changed } => {
                    if network_changed {
                        self.switchback.on_network_changed(now.1);
                    } else {
                        self.switchback.on_wake(now.1);
                    }
                    if let Err(end) = probe.enter_wake_probe(
                        io,
                        now.1,
                        probe_limit,
                        self.args.timing.probe_race_delay,
                        network_changed,
                    ) {
                        break end;
                    }
                }
                Wake::Cutover {
                    switchback,
                    res: Ok(ready),
                } => {
                    // 排空旧连接统一使用完整 request_timeout，避免唤醒替换误杀在途慢写 RPC。
                    let drain_timeout = self.args.timing.request_timeout;
                    // 同时首次接入的候选没有续传游标。两条线路水位不一致时按已接收游标重新握手，避免漏过中间事件。
                    if switchback
                        && ready.aligned_last_seq.is_some()
                        && ready.view.latest_seq != view.latest_seq
                    {
                        self.switchback.on_lan_urls_updated(Instant::now());
                        continue;
                    }
                    last_inbound_at = None;
                    last_inflight_probe_at = None;
                    self.swap_ready_conn(
                        ready,
                        SwapTarget {
                            io,
                            pending,
                            view: &mut view,
                            probe: &mut probe,
                            connected_at: &mut connected_at,
                        },
                        switchback,
                        drain_timeout,
                    );
                }
                Wake::Cutover {
                    switchback: false,
                    res: Err(ReplacementErr::Rejected(error)),
                } => break SessionEnd::from_rejection(error),
                Wake::Cutover {
                    switchback: false,
                    res: Err(ReplacementErr::Transient(message)),
                } => {
                    tracing::debug!(hub = %hub_id, %message, "唤醒替代建连失败，继续等待原连接探活结果");
                }
                Wake::Cutover {
                    switchback: true,
                    res:
                        Err(
                            ReplacementErr::Transient(message)
                            | ReplacementErr::Rejected(ErrorPayload {
                                detail: message, ..
                            }),
                        ),
                } => {
                    tracing::debug!(hub = %hub_id, %message, "后台局域网探优未达，保持当前中继连接");
                    self.switchback
                        .on_probe_failed(Instant::now(), &self.args.timing);
                }
                Wake::Incoming(item) => {
                    let allow_disarm = !woke_from_sleep;
                    let hb_interval = self.args.timing.heartbeat_interval;
                    match item {
                        Some(Ok(IncomingItem { received_at, frame })) => {
                            let effect =
                                self.on_frame(*frame, &mut view, pending, io, &mut probe.beat);
                            if matches!(
                                effect,
                                Ok(InboundEffect::Activity | InboundEffect::HeartbeatAcked)
                            ) {
                                last_inbound_at = Some(received_at);
                            }
                            match effect {
                                Ok(InboundEffect::HeartbeatAcked) => {
                                    if !switchback {
                                        probe.replacement = None;
                                    }
                                }
                                Ok(InboundEffect::Activity) => probe.ack_inbound(
                                    received_at,
                                    allow_disarm,
                                    received_at + hb_interval,
                                ),
                                Ok(InboundEffect::None) => {}
                                Err(end) => break end,
                            }
                            if std::mem::take(&mut self.lan_urls_updated)
                                && view.via == ConnectionVia::Relay
                            {
                                if switchback {
                                    probe.replacement = None;
                                }
                                self.switchback.on_lan_urls_updated(Instant::now());
                            }
                        }
                        Some(Err(end)) => break end,
                        None => break SessionEnd::Lost("读通道已关闭".into()),
                    }
                }
                Wake::Rpc(None) => break SessionEnd::Cancelled,
                Wake::Rpc(Some(rpc)) => {
                    let submitted_at = Instant::now();
                    if rpc.reply_tx.is_closed() || submitted_at >= rpc.deadline {
                        continue;
                    }
                    if rpc.session_epoch != self.session_seq {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Disconnected(hub_id.clone())));
                        continue;
                    }
                    reap_abandoned(pending);
                    if pending.len() >= MAX_PENDING_RPCS {
                        let _ = rpc
                            .reply_tx
                            .send(Err(ConnectorError::Timeout("并发在途请求已达上限".into())));
                        continue;
                    }
                    let permit = match try_reserve_rpc(&io.outgoing) {
                        Ok(permit) => permit,
                        Err(SendRpcError::Full) => {
                            let _ = rpc
                                .reply_tx
                                .send(Err(ConnectorError::Timeout("发送队列已满".into())));
                            continue;
                        }
                        Err(SendRpcError::Fatal(end)) => {
                            let _ = rpc
                                .reply_tx
                                .send(Err(ConnectorError::Disconnected(hub_id.clone())));
                            break end;
                        }
                    };
                    let id = next_id;
                    let retry = super::io::can_retry(&rpc.command);
                    let frame = ClientFrame::Request {
                        id,
                        command: rpc.command,
                    };
                    let payload = match encode_client_frame(&frame) {
                        Ok(payload) => payload,
                        Err(end) => {
                            let _ = rpc
                                .reply_tx
                                .send(Err(ConnectorError::Disconnected(hub_id.clone())));
                            break end;
                        }
                    };
                    next_id = next_id.saturating_add(1);
                    pending.insert(
                        id,
                        PendingWaiter {
                            retry: retry.then(|| OutboundRpc {
                                payload: payload.clone(),
                                deadline: rpc.deadline,
                            }),
                            reply_tx: rpc.reply_tx,
                            submitted_at,
                        },
                    );
                    permit.send(OutboundRpc {
                        payload,
                        deadline: rpc.deadline,
                    });
                }
                Wake::Timer => {
                    let tick = Instant::now();
                    let mut sent_hb = false;
                    let heartbeat_timeout = if last_inbound_at.is_some() {
                        self.args.timing.heartbeat_timeout
                    } else {
                        probe_limit
                    };
                    reap_abandoned(pending);
                    if let Err(end) = advance_beat_on_timeout(
                        &mut probe.beat,
                        io,
                        tick,
                        heartbeat_timeout,
                        probe_limit,
                    ) {
                        break end;
                    }
                    match &mut probe.beat {
                        Beat::Pending(p)
                            if p.is_probe && p.race_at.is_some_and(|at| tick >= at) =>
                        {
                            p.race_at = None;
                            let fresh_read = io.last_read_progress().is_some_and(|r| {
                                r > p.read_progress_mark && p.fresh_after.is_none_or(|g| r > g)
                            });
                            let uploading = io.write_started_at().is_some()
                                && !io.is_writing_hb(p.hb_seq)
                                && io
                                    .last_write_progress()
                                    .is_some_and(|w| w > p.progress_mark);
                            if !fresh_read && !uploading && probe.replacement.is_none() {
                                probe.replacement = Some(spawn_replacement(
                                    self.replacement_args(
                                        self.args.timing.handshake_timeout,
                                        false,
                                    ),
                                    self.cancel_rx.clone(),
                                ));
                            }
                        }
                        Beat::Idle(next) if tick >= *next => {
                            let spec = BeatSpec {
                                sent_at: tick,
                                deadline: tick + heartbeat_timeout,
                                is_probe: false,
                                race_at: None,
                                fresh_after: None,
                            };
                            if let Err(end) = probe.send_beat(io, spec) {
                                break end;
                            }
                            sent_hb = true;
                        }
                        _ => {}
                    }
                    // 在途 RPC 静默达到阈值且未被节流时，复用在途常规心跳或主动发起轻探活，防止死链卡满 30s 请求超时。
                    if !sent_hb
                        && inflight_at.is_some_and(|at| tick >= at)
                        && !pending.is_empty()
                        && !probe.beat.is_probe()
                    {
                        last_inflight_probe_at = Some(tick);
                        match &mut probe.beat {
                            Beat::Pending(p) => {
                                // 复用既有在途心跳令牌，仅收紧截止窗口而不覆写 `token_ts`/`hb_seq` 丢弃旧回执。
                                p.promote_to_probe(tick + probe_limit, None);
                            }
                            Beat::Idle(_) => {
                                let spec = BeatSpec {
                                    sent_at: tick,
                                    deadline: tick + probe_limit,
                                    is_probe: true,
                                    race_at: None,
                                    fresh_after: None,
                                };
                                if let Err(end) = probe.send_beat(io, spec) {
                                    break end;
                                }
                            }
                        }
                    } else if switchback_at.is_some_and(|at| tick >= at) && can_switchback {
                        probe.replacement = Some(spawn_replacement(
                            self.replacement_args(self.args.timing.switchback_probe_timeout, true),
                            self.cancel_rx.clone(),
                        ));
                    }
                }
            }
        };
        drop(probe);
        // 仅主动取消/退出时由 `ConnMachine::run` 统一中止排空任务；
        // 推测性回切 LAN 瞬断时保留健康 Relay 上的在途 RPC 排空任务继续完成。
        let healthy = last_inbound_at.is_some()
            && connected_at.elapsed() >= self.args.timing.min_healthy_duration;
        if healthy {
            self.attempt = 0;
            self.backoff = self.args.timing.backoff_initial;
        }
        (end, view.via, healthy)
    }

    pub(super) fn replacement_args(&self, timeout: Duration, lan_only: bool) -> ReplacementArgs {
        let base_name_rev = self
            .args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.hub_id())
            .map(|(rev, _)| *rev);
        let prefer_relay = !lan_only && self.switchback.prefer_relay();
        ReplacementArgs {
            dialer: Arc::clone(&self.args.dialer),
            config: self.args.config.clone(),
            since_seq: self.cursor,
            timeout,
            lan_head_start: self.args.timing.lan_head_start,
            lan_only,
            prefer_relay,
            base_name_rev,
        }
    }

    fn swap_ready_conn(
        &mut self,
        ready: ReadyConn,
        target: SwapTarget<'_>,
        switchback: bool,
        drain_timeout: Duration,
    ) {
        let hub_id = self.hub_id().to_owned();
        target.probe.replacement = ready.continuation;
        let old_io = std::mem::replace(target.io, ready.io);
        reap_abandoned(target.pending);
        let mut old_pending = std::mem::take(target.pending);
        if !switchback {
            super::io::transfer_reads(target.io, &mut old_pending, target.pending);
        }
        // 先捕获切链前修订号再合并新连接视图，避免新 Welcome 推高修订号后放行旧连接滞后改名回滚。
        let pre_swap_name_rev = self
            .args
            .hub_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&hub_id)
            .map(|(rev, _)| *rev);
        *target.view = self.commit_welcome(
            Some(target.view),
            ready.view,
            ready.aligned_last_seq,
            ready.base_name_rev,
        );
        if !switchback && old_pending.is_empty() {
            retire_dead_conn(old_io, old_pending, &hub_id);
        } else {
            spawn_drain_healthy_conn(
                &mut self.drain_tasks,
                old_io,
                old_pending,
                DrainContext {
                    hub_names: Arc::clone(&self.args.hub_names),
                    active_gens: Arc::clone(&self.args.active_gens),
                    state_tx: self.state_tx.clone(),
                    conn_gen: self.args.conn_gen,
                    base_name_rev: pre_swap_name_rev,
                    hub_id,
                },
                drain_timeout,
            );
        }
        let swapped_at = Instant::now();
        // 切链后重置建连计时起点，避免新链路秒断误用旧连接时长跳过降级与退避。
        *target.connected_at = swapped_at;
        target.probe.beat = Beat::Idle(swapped_at + self.args.timing.probe_race_delay);
        if switchback {
            self.lan_urls_updated = false;
            self.switchback
                .on_switched_to_lan(swapped_at, &self.args.timing);
        } else if target.view.via == ConnectionVia::Relay {
            self.switchback
                .on_entered_relay(swapped_at, &self.args.timing);
            if std::mem::take(&mut self.lan_urls_updated) {
                self.switchback.on_lan_urls_updated(swapped_at);
            }
        } else {
            self.lan_urls_updated = false;
            self.switchback.on_entered_lan();
        }
    }
}

struct SwapTarget<'a> {
    io: &'a mut ConnIo,
    pending: &'a mut Pending,
    view: &'a mut LiveView,
    probe: &'a mut ProbeState,
    connected_at: &'a mut Instant,
}

#[cfg(test)]
#[path = "steady_tests.rs"]
mod tests;
