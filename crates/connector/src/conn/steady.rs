//! 稳态事件循环：心跳保活、唤醒竞速替换、在途请求静默探活与中继→局域网回切。

use std::sync::Arc;
use std::time::SystemTime;

use mesh_protocol::{ClientFrame, ErrorPayload};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::traits::{ConnectionVia, ConnectorError, NetworkMode};

use super::beat::{
    Beat, disarm_probe_race, next_hb_token, next_inflight_check_at, next_timer_deadline,
    reap_abandoned, resumed, send_heartbeat, send_rpc,
};
use super::io::{ConnIo, Incoming, MAX_PENDING_RPCS, Pending};
use super::probe::{
    ReadyConn, ReplacementArgs, ReplacementErr, ReplacementTask, retire_dead_conn,
    spawn_drain_healthy_conn, spawn_replacement, wait_replacement,
};
use super::routes::build_lan_endpoints;
use super::session::LiveView;
use super::{ConnMachine, PendingRpc, SessionEnd, until_cancelled, wait_wake};

enum Wake {
    Cancel,
    ProbeNow,
    ReplacementDone(Result<ReadyConn, ReplacementErr>),
    SwitchbackDone(Result<ReadyConn, ReplacementErr>),
    Incoming(Option<Result<Incoming, SessionEnd>>),
    Rpc(Option<PendingRpc>),
    Timer,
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
        let mut last_hb_ts = 0i64;
        let mut next_hb_seq = 0u64;
        let mut last_inbound_at = connected_at;
        let mut last_inflight_probe_at: Option<Instant> = None;
        let mut beat = Beat::Idle { next: connected_at };
        let mut replacement: Option<ReplacementTask> = None;
        let mut switchback_task: Option<ReplacementTask> = None;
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
                &beat,
                last_inbound_at,
                last_inflight_probe_at,
                &self.args.timing,
            );
            let can_switchback = view.via == ConnectionVia::Relay
                && self.args.config.network_mode == NetworkMode::Auto
                && has_lan
                && replacement.is_none()
                && switchback_task.is_none()
                && !matches!(beat, Beat::Probe { .. });
            let switchback_at = can_switchback.then(|| self.switchback.next_due()).flatten();
            let deadline = next_timer_deadline(&beat, inflight_at, switchback_at);

            // 控制面优先于高频入站流，防止持续推流饿死心跳与打断指令。
            let wake = tokio::select! {
                biased;
                _ = until_cancelled(&mut cancel_rx) => Wake::Cancel,
                _ = wait_wake(&mut self.wake_rx) => Wake::ProbeNow,
                res = wait_replacement(&mut replacement) => Wake::ReplacementDone(res),
                res = wait_replacement(&mut switchback_task) => Wake::SwitchbackDone(res),
                _ = tokio::time::sleep_until(deadline) => Wake::Timer,
                rpc = self.rpc_rx.recv() => Wake::Rpc(rpc),
                incoming = io.incoming.recv() => Wake::Incoming(incoming),
            };
            // 系统休眠期间单调时钟停摆而壁钟继续前进：醒来时优先转入主动 Probe + 竞速替换。
            let now = (SystemTime::now(), Instant::now());
            let woke_from_sleep = !matches!(
                wake,
                Wake::Cancel
                    | Wake::ReplacementDone(_)
                    | Wake::SwitchbackDone(_)
                    | Wake::Rpc(None)
                    | Wake::Incoming(None | Some(Err(_)))
            ) && resumed(last_tick, now, self.args.timing.heartbeat_interval);
            last_tick = now;
            if woke_from_sleep {
                self.switchback.on_wake(now.1);
                if !matches!(beat, Beat::Probe { .. }) {
                    let (token_ts, hb_seq) = next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                    if let Err(end) = send_heartbeat(&io.heartbeat_tx, token_ts, hb_seq) {
                        break end;
                    }
                    beat = Beat::Probe {
                        deadline: now.1 + probe_limit,
                        token_ts,
                        sent_at: now.1,
                        race_at: Some(now.1 + self.args.timing.probe_race_delay),
                    };
                }
                if matches!(wake, Wake::Timer | Wake::ProbeNow) {
                    continue;
                }
            }

            match wake {
                Wake::Cancel => break SessionEnd::Cancelled,
                Wake::ProbeNow => {
                    self.switchback.on_wake(now.1);
                    // 合并同一轮主动探活内的重复唤醒，不延长截止时刻；若为在途静默探活则补挂竞速定时器。
                    if let Beat::Probe { race_at, .. } = &mut beat {
                        if race_at.is_none() && replacement.is_none() {
                            *race_at = Some(now.1 + self.args.timing.probe_race_delay);
                        }
                        continue;
                    }
                    switchback_task = None;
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
                        race_at: Some(sent_at + self.args.timing.probe_race_delay),
                    };
                }
                Wake::ReplacementDone(Ok(ready)) => {
                    let old_io = std::mem::replace(io, ready.io);
                    let old_pending = std::mem::take(pending);
                    retire_dead_conn(old_io, old_pending, &self.args.frames, &hub_id);
                    switchback_task = None;
                    self.apply_swapped_view(&mut view, ready.view, ready.aligned_last_seq);
                    let swapped_at = Instant::now();
                    last_inbound_at = swapped_at;
                    beat = Beat::Idle {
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
                    beat = Beat::Idle {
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
                Wake::Incoming(item) => match item {
                    Some(Ok(Incoming::Preview(ticket))) => {
                        last_inbound_at = Instant::now();
                        self.args.frames.release(ticket);
                        disarm_probe_race(&mut beat, &mut replacement);
                        if matches!(beat, Beat::WaitAck { .. }) {
                            beat = Beat::Idle {
                                next: last_inbound_at + self.args.timing.heartbeat_interval,
                            };
                        }
                    }
                    Some(Ok(Incoming::Wire(frame))) => {
                        last_inbound_at = Instant::now();
                        if let Err(end) =
                            self.on_frame(*frame, &mut view, pending, &mut beat, &mut replacement)
                        {
                            break end;
                        }
                    }
                    Some(Err(end)) => break end,
                    None => break SessionEnd::Lost("读通道已关闭".into()),
                },
                Wake::Rpc(None) => break SessionEnd::Cancelled,
                Wake::Rpc(Some(rpc)) => {
                    if rpc.reply_tx.is_closed() || Instant::now() >= rpc.deadline {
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
                    pending.insert(id, rpc.reply_tx);
                    if let Err(end) = send_rpc(&io.outgoing, &frame, rpc.deadline) {
                        break end;
                    }
                }
                Wake::Timer => {
                    let tick = Instant::now();
                    let mut sent_hb = false;
                    reap_abandoned(pending, &self.args.frames, &hub_id);
                    match beat {
                        Beat::WaitAck {
                            expected_ts,
                            hb_seq,
                            sent_at,
                            extended: false,
                            deadline,
                        } if tick >= deadline && io.sent_hb_seq() < hb_seq => {
                            beat = Beat::WaitAck {
                                deadline: tick + self.args.timing.heartbeat_timeout,
                                expected_ts,
                                hb_seq,
                                sent_at,
                                extended: true,
                            };
                        }
                        Beat::WaitAck { deadline, .. } | Beat::Probe { deadline, .. }
                            if tick >= deadline =>
                        {
                            break SessionEnd::Lost("心跳超时".into());
                        }
                        Beat::Probe {
                            ref mut race_at, ..
                        } if race_at.is_some_and(|at| tick >= at) => {
                            *race_at = None;
                            if replacement.is_none() {
                                replacement = Some(spawn_replacement(ReplacementArgs {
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
                                next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                            if let Err(end) = send_heartbeat(&io.heartbeat_tx, expected_ts, hb_seq)
                            {
                                break end;
                            }
                            sent_hb = true;
                            beat = Beat::WaitAck {
                                deadline: tick + self.args.timing.heartbeat_timeout,
                                expected_ts,
                                hb_seq,
                                sent_at: tick,
                                extended: false,
                            };
                        }
                        _ => {}
                    }
                    // 在途 RPC 静默达到阈值且未被节流时，主动触发轻探活，防止死链卡满 30s 请求超时。
                    if !sent_hb
                        && inflight_at.is_some_and(|at| tick >= at)
                        && !pending.is_empty()
                        && !matches!(beat, Beat::Probe { .. })
                    {
                        let (token_ts, hb_seq) = next_hb_token(&mut last_hb_ts, &mut next_hb_seq);
                        if let Err(end) = send_heartbeat(&io.heartbeat_tx, token_ts, hb_seq) {
                            break end;
                        }
                        last_inflight_probe_at = Some(tick);
                        let next_deadline = match beat {
                            Beat::WaitAck { deadline, .. } => deadline.min(tick + probe_limit),
                            _ => tick + probe_limit,
                        };
                        beat = Beat::Probe {
                            deadline: next_deadline,
                            token_ts,
                            sent_at: tick,
                            race_at: None,
                        };
                    } else if switchback_at.is_some_and(|at| tick >= at)
                        && can_switchback
                        && switchback_task.is_none()
                    {
                        switchback_task = Some(spawn_replacement(ReplacementArgs {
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
        drop(replacement);
        drop(switchback_task);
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
