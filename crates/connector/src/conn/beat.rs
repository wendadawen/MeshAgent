//! 心跳状态机、探活节流、定时计算与心跳发送辅助函数。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mesh_protocol::ClientFrame;
use mesh_transport::shared::WS_WRITE_TIMEOUT;
use tokio::time::Instant;

use super::ConnTiming;
use super::SessionEnd;
use super::io::{ConnIo, HeartbeatSlot, OutboundHeartbeat, Pending};
use super::probe::ReplacementTask;

/// 在途心跳与主动探活共用状态：通过 `is_probe` 区分常规心跳（普通业务帧可解除）与严格探活。
#[derive(Debug, Clone, Copy)]
pub(super) struct PendingBeat {
    pub(super) deadline: Instant,
    pub(super) token_ts: i64,
    pub(super) hb_seq: u64,
    pub(super) sent_at: Instant,
    /// 排队或上次顺延时的底层写进展基准；分片持续推进时可顺延，写卡死时按期判死。
    pub(super) progress_mark: Instant,
    /// 排队或上次顺延时的底层入站分片读进展基准；服务端持续流式下发大帧分片时可顺延，真断流按期判死。
    pub(super) read_progress_mark: Instant,
    /// 无分片进展回报时，单次在途写入最多允许顺延一次（并受底层 `WS_WRITE_TIMEOUT` 封顶）。
    pub(super) stalled_extended: bool,
    /// 是否已观测到该心跳真正发上底层连接并按上线时刻起算 RTT 窗口。
    pub(super) wired: bool,
    /// `true` 表示主动探活（严格匹配单调令牌），`false` 表示常规心跳。
    pub(super) is_probe: bool,
    /// 唤醒/休眠恢复后的替代建连竞速触发时刻；在途静默探活或已收到确认新帧时为 `None`。
    pub(super) race_at: Option<Instant>,
    /// 唤醒或休眠恢复后标记的探活起点：早于或等于该时刻到达的滞留入站帧禁止提前撤防 `race_at`。
    pub(super) fresh_after: Option<Instant>,
    /// `enter_wake_probe`/`promote_to_probe` 设定的硬截止上限：防止 `!p.wired` 重算 RTT 时击穿钳位给死链续命。
    pub(super) deadline_cap: Option<Instant>,
}

impl PendingBeat {
    pub(super) fn promote_to_probe(&mut self, deadline_cap: Instant, race_at: Option<Instant>) {
        self.is_probe = true;
        self.deadline = self.deadline.min(deadline_cap);
        self.deadline_cap = Some(match self.deadline_cap {
            Some(prev) => prev.min(self.deadline),
            None => self.deadline,
        });
        self.race_at = race_at;
        self.fresh_after = None;
    }
}

pub(super) struct BeatSpec {
    pub(super) sent_at: Instant,
    pub(super) deadline: Instant,
    pub(super) is_probe: bool,
    pub(super) race_at: Option<Instant>,
    pub(super) fresh_after: Option<Instant>,
}

pub(super) enum Beat {
    Idle(Instant),
    Pending(PendingBeat),
}

impl Beat {
    pub(super) fn send(
        io: &ConnIo,
        last_ts: &mut i64,
        seq: &mut u64,
        spec: BeatSpec,
    ) -> Result<Self, SessionEnd> {
        let (token_ts, hb_seq) = next_hb_token(last_ts, seq);
        send_heartbeat(&io.heartbeat, token_ts, hb_seq)?;
        Ok(Self::Pending(PendingBeat {
            deadline: spec.deadline,
            token_ts,
            hb_seq,
            sent_at: spec.sent_at,
            progress_mark: io.last_write_progress().unwrap_or(spec.sent_at),
            read_progress_mark: io.last_read_progress().unwrap_or(spec.sent_at),
            stalled_extended: false,
            wired: false,
            is_probe: spec.is_probe,
            race_at: spec.race_at,
            fresh_after: spec.fresh_after,
            deadline_cap: None,
        }))
    }
    pub(super) fn is_probe(&self) -> bool {
        matches!(self, Self::Pending(p) if p.is_probe)
    }

    pub(super) fn is_wait_ack(&self) -> bool {
        matches!(self, Self::Pending(p) if !p.is_probe)
    }
}

/// 若底层流在探活基准之后有新的入站分片字节到达，证明服务端正在健康下发大响应，顺延心跳截止避免误杀。
fn try_extend_on_read_progress(
    p: &mut PendingBeat,
    io: &ConnIo,
    tick: Instant,
    step_limit: Duration,
) -> bool {
    let Some(read_at) = io.last_read_progress() else {
        return false;
    };
    if read_at <= p.read_progress_mark || p.fresh_after.is_some_and(|guard| read_at <= guard) {
        return false;
    }
    p.read_progress_mark = read_at;
    p.stalled_extended = false;
    let next_deadline = read_at + step_limit;
    if next_deadline > tick {
        p.deadline = next_deadline;
        return true;
    }
    false
}

/// 定时器到达 `deadline` 时判定心跳是否超时：
/// - 若心跳已实际写上底层连接且尚未重算 RTT，按真实上线时刻 `hb_sent_at` 给足一个窗口；
/// - 若底层入站分片读持续推进（如服务端正分片传输数 MiB 大响应阻塞 `HeartbeatAck`），按 `window.min(WS_WRITE_TIMEOUT)` 顺延；
/// - 若心跳仍在写队列等待且底层分片写持续推进，按 `window.min(WS_WRITE_TIMEOUT)` 顺延；
/// - 其余情况（真正无收发进展或上线后满 RTT 无回执）立即判定心跳超时。
pub(super) fn advance_beat_on_timeout(
    beat: &mut Beat,
    io: &ConnIo,
    tick: Instant,
    hb_timeout: Duration,
    probe_limit: Duration,
) -> Result<(), SessionEnd> {
    let Beat::Pending(p) = beat else {
        return Ok(());
    };
    let window = if p.is_probe { probe_limit } else { hb_timeout };
    if tick < p.deadline {
        return Ok(());
    }
    let step_limit = window.min(WS_WRITE_TIMEOUT);
    if let Some(actual_sent_at) = io.hb_sent_at(p.hb_seq) {
        let rtt_deadline = match p.deadline_cap {
            Some(cap) => (actual_sent_at + window).min(cap),
            None => actual_sent_at + window,
        };
        if !p.wired && rtt_deadline > tick {
            p.wired = true;
            p.sent_at = actual_sent_at;
            p.deadline = rtt_deadline;
            return Ok(());
        }
        if try_extend_on_read_progress(p, io, tick, step_limit) {
            return Ok(());
        }
        return Err(SessionEnd::Lost("心跳超时".into()));
    }
    if try_extend_on_read_progress(p, io, tick, step_limit) {
        return Ok(());
    }
    // 心跳本身已出队且正在写底层通道：未被前序大帧阻塞，按 deadline 准时判死避免半开死链超时翻倍。
    if io.is_writing_hb(p.hb_seq) {
        return Err(SessionEnd::Lost("心跳超时".into()));
    }
    // 心跳尚未发出：只要底层写通道相对上次检查点有真实分片推进即可继续顺延；
    // 若尚未观测到分片推进但确实有单帧在写，则仅允许按 `window` 受限顺延一次且不得超过 `write_started + WS_WRITE_TIMEOUT`。
    if let Some(progress_at) = io.last_write_progress()
        && progress_at > p.progress_mark
        && p.fresh_after.is_none_or(|guard| progress_at > guard)
    {
        p.progress_mark = progress_at;
        p.stalled_extended = false;
        let next_deadline = progress_at + step_limit;
        if next_deadline > tick {
            p.deadline = next_deadline;
            return Ok(());
        }
    }
    if !p.stalled_extended
        && let Some(started_at) = io.write_started_at()
    {
        let mut cap = (tick + step_limit).min(started_at + WS_WRITE_TIMEOUT);
        if let Some(dc) = p.deadline_cap {
            cap = cap.min(dc);
        }
        if cap > tick {
            p.stalled_extended = true;
            p.deadline = cap;
            return Ok(());
        }
    }
    Err(SessionEnd::Lost("心跳超时".into()))
}

/// 计算下一次在途请求静默主动探活时刻（无在途请求或已在主动探活时返回 `None`）。
/// 以 `last_inbound_at.max(inflight_since)` 为起点，避免空闲超过阈值后任意新 RPC 在 0ms 误触发探活。
pub(super) fn next_inflight_check_at(
    pending: &Pending,
    beat: &Beat,
    last_inbound_at: Instant,
    last_inflight_probe_at: Option<Instant>,
    timing: &ConnTiming,
) -> Option<Instant> {
    if beat.is_probe() {
        return None;
    }
    let inflight_since = pending.values().map(|w| w.submitted_at).min()?;
    let silent_at = last_inbound_at.max(inflight_since) + timing.inflight_silent_check;
    Some(match last_inflight_probe_at {
        Some(last) => silent_at.max(last + timing.inflight_probe_cooldown),
        None => silent_at,
    })
}

/// 取心跳、竞速替代、在途静默探活及中继回切各定时器的最早到期时刻。
pub(super) fn next_timer_deadline(
    beat: &Beat,
    inflight_at: Option<Instant>,
    switchback_at: Option<Instant>,
) -> Instant {
    let mut due = match beat {
        Beat::Idle(next) => *next,
        Beat::Pending(p) => match p.race_at {
            Some(at) if p.is_probe => p.deadline.min(at),
            _ => p.deadline,
        },
    };
    if let Some(at) = inflight_at {
        due = due.min(at);
    }
    if let Some(at) = switchback_at {
        due = due.min(at);
    }
    due
}

pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(super) fn next_hb_token(last_ts: &mut i64, seq: &mut u64) -> (i64, u64) {
    let ts = now_millis().max(last_ts.saturating_add(1));
    *last_ts = ts;
    *seq = seq.saturating_add(1);
    (ts, *seq)
}

pub(super) fn resumed(
    last: (SystemTime, Instant),
    now: (SystemTime, Instant),
    interval: Duration,
) -> bool {
    now.0
        .duration_since(last.0)
        .is_ok_and(|wall| wall.saturating_sub(now.1.duration_since(last.1)) > interval)
}

pub(super) fn send_heartbeat(slot: &HeartbeatSlot, ts: i64, seq: u64) -> Result<(), SessionEnd> {
    let payload = serde_json::to_vec(&ClientFrame::Heartbeat { ts })
        .map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    slot.push(OutboundHeartbeat { seq, payload })
}

/// 稳态循环持有的心跳、唤醒竞速与局域网探优状态。
pub(super) struct ProbeState {
    last_hb_ts: i64,
    next_hb_seq: u64,
    pub(super) beat: Beat,
    pub(super) replacement: Option<ReplacementTask>,
}

impl ProbeState {
    pub(super) fn waiting_for_route(&self) -> bool {
        matches!(self.beat, Beat::Pending(p) if p.race_at.is_some())
            || self
                .replacement
                .as_ref()
                .is_some_and(|task| !task.switchback)
    }
    pub(super) fn new(connected_at: Instant) -> Self {
        Self {
            last_hb_ts: 0,
            next_hb_seq: 0,
            beat: Beat::Idle(connected_at),
            replacement: None,
        }
    }

    /// 统一进入唤醒探活：`force_refresh` 为真（休眠唤醒）时无条件重发心跳并设置滞留帧防撤防基准；
    /// 否则合并同一轮主动探活内的重复唤醒，并在存在未发出的在途常规心跳时直接复用其令牌。
    pub(super) fn enter_wake_probe(
        &mut self,
        io: &ConnIo,
        now: Instant,
        probe_limit: Duration,
        race_delay: Duration,
        force_refresh: bool,
    ) -> Result<(), SessionEnd> {
        if force_refresh {
            self.replacement = None;
        } else if let Beat::Pending(p) = &mut self.beat {
            if p.is_probe {
                if p.race_at.is_none() && self.replacement.is_none() {
                    p.race_at = Some(now + race_delay);
                }
                return Ok(());
            }
            if io.hb_sent_at(p.hb_seq).is_none() {
                p.promote_to_probe(now + probe_limit, Some(now + race_delay));
                p.fresh_after = Some(now);
                return Ok(());
            }
        }
        let sent_at = Instant::now();
        let (next_deadline, deadline_cap) = if force_refresh {
            (sent_at + probe_limit, Some(sent_at + probe_limit))
        } else {
            match self.beat {
                Beat::Pending(p) if !p.is_probe && p.deadline < sent_at + probe_limit => {
                    (p.deadline, Some(p.deadline))
                }
                _ => (sent_at + probe_limit, Some(sent_at + probe_limit)),
            }
        };
        self.send_beat(
            io,
            BeatSpec {
                sent_at,
                deadline: next_deadline,
                is_probe: true,
                race_at: Some(sent_at + race_delay),
                fresh_after: Some(sent_at),
            },
        )?;
        if let Beat::Pending(p) = &mut self.beat {
            p.deadline_cap = deadline_cap;
        }
        Ok(())
    }

    pub(super) fn send_beat(&mut self, io: &ConnIo, spec: BeatSpec) -> Result<(), SessionEnd> {
        self.beat = Beat::send(io, &mut self.last_hb_ts, &mut self.next_hb_seq, spec)?;
        Ok(())
    }

    pub(super) fn ack_inbound(
        &mut self,
        received_at: Instant,
        allow_disarm: bool,
        next_idle: Instant,
    ) {
        disarm_probe_race(
            &mut self.beat,
            &mut self.replacement,
            received_at,
            allow_disarm,
        );
        if allow_disarm && self.beat.is_wait_ack() {
            self.beat = Beat::Idle(next_idle);
        }
    }
}

/// 收到确认的新下行帧时取消后台替代建连竞速（休眠唤醒当轮或滞留旧帧禁止撤防）。
pub(super) fn disarm_probe_race(
    beat: &mut Beat,
    replacement: &mut Option<ReplacementTask>,
    received_at: Instant,
    allow_disarm: bool,
) {
    if !allow_disarm {
        return;
    }
    if let Beat::Pending(p) = beat
        && p.is_probe
        && p.fresh_after.is_some_and(|guard| received_at <= guard)
    {
        return;
    }
    if replacement.as_ref().is_some_and(|task| !task.switchback) {
        *replacement = None;
    }
    if let Beat::Pending(p) = beat
        && p.is_probe
    {
        p.race_at = None;
    }
}
