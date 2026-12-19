//! 稳态事件循环：心跳保活、唤醒竞速替换、在途请求静默探活与中继→局域网回切。

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use mesh_protocol::{ClientFrame, ErrorPayload};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::traits::{ConnectionVia, ConnectorError, NetworkMode};

use super::beat::{
    Beat, advance_beat_on_timeout, disarm_probe_race, next_hb_token, next_inflight_check_at,
    next_timer_deadline, reap_abandoned, resumed, send_heartbeat, send_rpc,
};
use super::io::{ConnIo, Incoming, IncomingItem, MAX_PENDING_RPCS, Pending, PendingWaiter};
use super::probe::{
    ReadyConn, ReplacementArgs, ReplacementErr, ReplacementTask, retire_dead_conn,
    spawn_drain_healthy_conn, spawn_replacement, wait_replacement,
};
use super::routes::build_lan_endpoints;
use super::session::{InboundContext, LiveView};
use super::{ConnMachine, PendingRpc, SessionEnd, until_cancelled, wait_wake};

/// 半开替代切链（`ReplacementDone`）时旧连接仅保留极短收尾窗口，避免长时间保活死套接字。
const REPLACEMENT_DRAIN_CAP: Duration = Duration::from_millis(500);

enum Wake {
    Cancel,
    ProbeNow,
    ReplacementDone(Result<ReadyConn, ReplacementErr>),
    SwitchbackDone(Result<ReadyConn, ReplacementErr>),
    DrainReaped,
    Incoming(Option<Result<IncomingItem, SessionEnd>>),
    Rpc(Option<PendingRpc>),
    Timer,
}

struct ProbeState {
    last_hb_ts: i64,
    next_hb_seq: u64,
    beat: Beat,
    replacement: Option<ReplacementTask>,
    switchback_task: Option<ReplacementTask>,
}

impl ProbeState {
    fn new(connected_at: Instant) -> Self {
        Self {
            last_hb_ts: 0,
            next_hb_seq: 0,
            beat: Beat::Idle { next: connected_at },
            replacement: None,
            switchback_task: None,
        }
    }

    /// 统一进入唤醒探活：`force_refresh` 为真（休眠唤醒）时无条件重发心跳并设置滞留帧防撤防基准；
    /// 否则合并同一轮主动探活内的重复唤醒，并在存在未发出的在途 `WaitAck` 时直接复用其令牌。
    fn enter_wake_probe(
        &mut self,
        io: &ConnIo,
        now: Instant,
        probe_limit: Duration,
        race_delay: Duration,
        force_refresh: bool,
    ) -> Result<(), SessionEnd> {
        self.switchback_task = None;
        if force_refresh {
            self.replacement = None;
        } else if let Beat::Probe { race_at, .. } = &mut self.beat {
            if race_at.is_none() && self.replacement.is_none() {
                *race_at = Some(now + race_delay);
            }
            return Ok(());
        } else if let Beat::WaitAck {
            deadline,
            expected_ts,
            hb_seq,
            sent_at,
            progress_mark,
            stalled_extended,
            wired,
        } = self.beat
            && io.hb_sent_at(hb_seq).is_none()
        {
            self.beat = Beat::Probe {
                deadline: deadline.min(now + probe_limit),
                token_ts: expected_ts,
                hb_seq,
                sent_at,
                progress_mark,
                stalled_extended,
                wired,
                race_at: Some(now + race_delay),
                fresh_after: None,
            };
            return Ok(());
        }
        let (token_ts, hb_seq) = next_hb_token(&mut self.last_hb_ts, &mut self.next_hb_seq);
        send_heartbeat(&io.heartbeat, token_ts, hb_seq)?;
        let sent_at = Instant::now();
        let next_deadline = if force_refresh {
            sent_at + probe_limit
        } else {
            match self.beat {
                Beat::WaitAck { deadline, .. } => deadline.min(sent_at + probe_limit),
                _ => sent_at + probe_limit,
            }
        };
        let progress_mark = io.last_write_progress().unwrap_or(sent_at);
        self.beat = Beat::Probe {
            deadline: next_deadline,
            token_ts,
            hb_seq,
            sent_at,
            progress_mark,
            stalled_extended: false,
            wired: false,
            race_at: Some(sent_at + race_delay),
            fresh_after: force_refresh.then_some(sent_at),
        };
        Ok(())
    }
}

impl ConnMachine {
    pub(super) async fn steady(
        &mut self,
        io: &mut ConnIo,
        mut view: LiveView,
        pending: &mut Pending,
    ) -> SessionEnd {
        // 排空拨号/握手期间残留的旧唤醒代际，杜绝建连第 0ms 误触发主动探活。
        let _ = self.wake_rx.borrow_and_update();
        let connected_at = Instant::now();
        if view.via == ConnectionVia::Relay {
            self.switchback
                .on_entered_relay(connected_at, &self.args.timing);
        } else {
            self.switchback.on_entered_lan();
        }
        let has_lan = !build_lan_endpoints(&self.args.config).is_empty();
        let mut next_id = 1u64;
        let mut last_inbound_at = connected_at;
        let mut last_inflight_probe_at: Option<Instant> = None;
        let mut probe = ProbeState::new(connected_at);
        let mut drain_tasks: JoinSet<()> = JoinSet::new();
        let mut cancel_rx = self.cancel_rx.clone();
        let hub_id = self.hub_id().to_owned();
        let mut last_tick = (SystemTime::now(), connected_at);
        let probe_limit = self
            .args
            .timing
            .heartbeat_timeout
            .min(self.args.timing.probe_timeout);

        let end = loop {
            let inflight_at = next_inflight_check_at(
                pending,
                &probe.beat,
                last_inbound_at,
                last_inflight_probe_at,
                &self.args.timing,
            );
            let can_switchback = view.via == ConnectionVia::Relay
                && self.args.config.network_mode == NetworkMode::Auto
                && has_lan
                && probe.replacement.is_none()
                && probe.switchback_task.is_none()
                && !matches!(probe.beat, Beat::Probe { .. });
            let switchback_at = can_switchback.then(|| self.switchback.next_due()).flatten();
            let deadline = next_timer_deadline(&probe.beat, inflight_at, switchback_at);

            // 控制面优先于高频入站流，防止持续推流饿死心跳与打断指令。
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                _ = wait_wake(&mut self.wake_rx) => Wake::ProbeNow,
                res = wait_replacement(&mut probe.replacement) => Wake::ReplacementDone(res),
                res = wait_replacement(&mut probe.switchback_task) => Wake::SwitchbackDone(res),
                Some(_) = drain_tasks.join_next(), if !drain_tasks.is_empty() => Wake::DrainReaped,
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                rpc = self.rpc_rx.recv() => Wake::Rpc(rpc),
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
            };
            // 系统休眠期间单调时钟停摆而壁钟继续前进：醒来时无条件重发探活并刷新截止与竞速。
            let now = (SystemTime::now(), Instant::now());
            let woke_from_sleep = !matches!(
                wake,
                Wake::Cancel
                    | Wake::ReplacementDone(Ok(_) | Err(ReplacementErr::Rejected(_)))
                    | Wake::SwitchbackDone(Ok(_))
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
                        | Wake::ProbeNow
                        | Wake::DrainReaped
                        | Wake::SwitchbackDone(Err(_))
                        | Wake::ReplacementDone(Err(ReplacementErr::Transient(_)))
                ) {
                    continue;
                }
            }

            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::DrainReaped => {}
                Wake::ProbeNow => {
                    self.switchback.on_wake(now.1);
                    if let Err(end) = probe.enter_wake_probe(
                        io,
                        now.1,
                        probe_limit,
                        self.args.timing.probe_race_delay,
                        false,
                    ) {
                        break end;
                    }
                }
                Wake::ReplacementDone(Ok(ready)) => {
                    let old_io = std::mem::replace(io, ready.io);
                    old_io.deactivate_frames();
                    let frame_gen = self.args.frames.activate_conn(&hub_id);
                    io.activate_frames(frame_gen);
                    reap_abandoned(pending, &self.args.frames, &hub_id);
                    let old_pending = std::mem::take(pending);
                    if old_pending.is_empty() {
                        retire_dead_conn(old_io, old_pending, &self.args.frames, &hub_id);
                    } else {
                        spawn_drain_healthy_conn(
                            &mut drain_tasks,
                            old_io,
                            old_pending,
                            Arc::clone(&self.args.frames),
                            hub_id.clone(),
                            probe_limit.min(REPLACEMENT_DRAIN_CAP),
                        );
                    }
                    probe.switchback_task = None;
                    self.apply_swapped_view(&mut view, ready.view, ready.aligned_last_seq);
                    let swapped_at = Instant::now();
                    last_inbound_at = swapped_at;
                    probe.beat = Beat::Idle {
                        next: swapped_at + self.args.timing.heartbeat_interval,
                    };
                    if view.via == ConnectionVia::Relay {
                        self.switchback
                            .on_entered_relay(swapped_at, &self.args.timing);
                    } else {
                        self.switchback.on_entered_lan();
                    }
                    self.publish_connected(&view);
                }
                Wake::ReplacementDone(Err(ReplacementErr::Rejected(error))) => {
                    break SessionEnd::from_rejection(error);
                }
                Wake::ReplacementDone(Err(ReplacementErr::Transient(message))) => {
                    tracing::debug!(hub = %hub_id, %message, "唤醒替代建连失败，继续等待原连接探活结果");
                }
                Wake::SwitchbackDone(Ok(ready)) => {
                    let old_io = std::mem::replace(io, ready.io);
                    old_io.deactivate_frames();
                    let frame_gen = self.args.frames.activate_conn(&hub_id);
                    io.activate_frames(frame_gen);
                    reap_abandoned(pending, &self.args.frames, &hub_id);
                    let old_pending = std::mem::take(pending);
                    spawn_drain_healthy_conn(
                        &mut drain_tasks,
                        old_io,
                        old_pending,
                        Arc::clone(&self.args.frames),
                        hub_id.clone(),
                        self.args.timing.request_timeout,
                    );
                    self.apply_swapped_view(&mut view, ready.view, ready.aligned_last_seq);
                    let swapped_at = Instant::now();
                    last_inbound_at = swapped_at;
                    probe.beat = Beat::Idle {
                        next: swapped_at + self.args.timing.heartbeat_interval,
                    };
                    self.switchback
                        .on_switched_to_lan(swapped_at, &self.args.timing);
                    self.publish_connected(&view);
                }
                Wake::SwitchbackDone(Err(
                    ReplacementErr::Transient(message)
                    | ReplacementErr::Rejected(ErrorPayload {
                        detail: message, ..
                    }),
                )) => {
                    tracing::debug!(hub = %hub_id, %message, "后台局域网探优未达，保持当前中继连接");
                    self.switchback
                        .on_probe_failed(Instant::now(), &self.args.timing);
                }
                Wake::Incoming(item) => {
                    let allow_disarm = !woke_from_sleep;
                    match item {
                        Some(Ok(IncomingItem {
                            received_at,
                            kind: Incoming::Preview(ticket),
                        })) => {
                            last_inbound_at = Instant::now();
                            self.args.frames.release(ticket);
                            disarm_probe_race(
                                &mut probe.beat,
                                &mut probe.replacement,
                                received_at,
                                allow_disarm,
                            );
                            if allow_disarm && matches!(probe.beat, Beat::WaitAck { .. }) {
                                probe.beat = Beat::Idle {
                                    next: last_inbound_at + self.args.timing.heartbeat_interval,
                                };
                            }
                        }
                        Some(Ok(IncomingItem {
                            received_at,
                            kind: Incoming::Wire(frame),
                        })) => {
                            last_inbound_at = Instant::now();
                            if let Err(end) = self.on_frame(
                                *frame,
                                &mut view,
                                pending,
                                InboundContext {
                                    io,
                                    beat: &mut probe.beat,
                                    replacement: &mut probe.replacement,
                                    received_at,
                                    allow_disarm,
                                },
                            ) {
                                break end;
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
                    pending.insert(
                        id,
                        PendingWaiter {
                            reply_tx: rpc.reply_tx,
                            submitted_at,
                        },
                    );
                    if let Err(end) = send_rpc(&io.outgoing, &frame, rpc.deadline) {
                        break end;
                    }
                }
                Wake::Timer => {
                    let tick = Instant::now();
                    let mut sent_hb = false;
                    reap_abandoned(pending, &self.args.frames, &hub_id);
                    if let Err(end) = advance_beat_on_timeout(
                        &mut probe.beat,
                        io,
                        tick,
                        self.args.timing.heartbeat_timeout,
                        probe_limit,
                    ) {
                        break end;
                    }
                    match probe.beat {
                        Beat::Probe {
                            ref mut race_at, ..
                        } if race_at.is_some_and(|at| tick >= at) => {
                            *race_at = None;
                            if probe.replacement.is_none() {
                                probe.replacement = Some(spawn_replacement(ReplacementArgs {
                                    dialer: Arc::clone(&self.args.dialer),
                                    config: self.args.config.clone(),
                                    frames: Arc::clone(&self.args.frames),
                                    since_seq: self.synced.then_some(self.last_seq),
                                    timeout: self.args.timing.handshake_timeout,
                                    lan_only: false,
                                }));
                            }
                        }
                        Beat::Idle { next } if tick >= next => {
                            let (expected_ts, hb_seq) =
                                next_hb_token(&mut probe.last_hb_ts, &mut probe.next_hb_seq);
                            if let Err(end) = send_heartbeat(&io.heartbeat, expected_ts, hb_seq) {
                                break end;
                            }
                            sent_hb = true;
                            let progress_mark = io.last_write_progress().unwrap_or(tick);
                            probe.beat = Beat::WaitAck {
                                deadline: tick + self.args.timing.heartbeat_timeout,
                                expected_ts,
                                hb_seq,
                                sent_at: tick,
                                progress_mark,
                                stalled_extended: false,
                                wired: false,
                            };
                        }
                        _ => {}
                    }
                    // 在途 RPC 静默达到阈值且未被节流时，复用在途 `WaitAck` 或主动发起轻探活，防止死链卡满 30s 请求超时。
                    if !sent_hb
                        && inflight_at.is_some_and(|at| tick >= at)
                        && !pending.is_empty()
                        && !matches!(probe.beat, Beat::Probe { .. })
                    {
                        last_inflight_probe_at = Some(tick);
                        match probe.beat {
                            Beat::WaitAck {
                                deadline,
                                expected_ts,
                                hb_seq,
                                sent_at,
                                progress_mark,
                                stalled_extended,
                                wired,
                            } => {
                                // 复用既有在途心跳令牌，仅收紧截止窗口而不覆写 `token_ts`/`hb_seq` 丢弃旧回执。
                                probe.beat = Beat::Probe {
                                    deadline: deadline.min(tick + probe_limit),
                                    token_ts: expected_ts,
                                    hb_seq,
                                    sent_at,
                                    progress_mark,
                                    stalled_extended,
                                    wired,
                                    race_at: None,
                                    fresh_after: None,
                                };
                            }
                            Beat::Idle { .. } => {
                                let (token_ts, hb_seq) =
                                    next_hb_token(&mut probe.last_hb_ts, &mut probe.next_hb_seq);
                                if let Err(end) = send_heartbeat(&io.heartbeat, token_ts, hb_seq) {
                                    break end;
                                }
                                let progress_mark = io.last_write_progress().unwrap_or(tick);
                                probe.beat = Beat::Probe {
                                    deadline: tick + probe_limit,
                                    token_ts,
                                    hb_seq,
                                    sent_at: tick,
                                    progress_mark,
                                    stalled_extended: false,
                                    wired: false,
                                    race_at: None,
                                    fresh_after: None,
                                };
                            }
                            Beat::Probe { .. } => {}
                        }
                    } else if switchback_at.is_some_and(|at| tick >= at)
                        && can_switchback
                        && probe.switchback_task.is_none()
                    {
                        probe.switchback_task = Some(spawn_replacement(ReplacementArgs {
                            dialer: Arc::clone(&self.args.dialer),
                            config: self.args.config.clone(),
                            frames: Arc::clone(&self.args.frames),
                            since_seq: self.synced.then_some(self.last_seq),
                            timeout: self.args.timing.switchback_probe_timeout,
                            lan_only: true,
                        }));
                    }
                }
            }
        };
        drop(probe);
        drain_tasks.abort_all();
        // 仅当连接稳定存活达到最小健康时长后才复位重连退避，避免握手后秒断陷入 200ms 自旋风暴。
        if connected_at.elapsed() >= self.args.timing.min_healthy_duration {
            self.attempt = 0;
            self.backoff = self.args.timing.backoff_initial;
            self.last_rewake = None;
            self.consecutive_rewakes = 0;
        }
        end
    }
}

#[cfg(test)]
#[path = "steady_tests.rs"]
mod tests;
