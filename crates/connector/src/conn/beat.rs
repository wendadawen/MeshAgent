//! 心跳状态机、探活节流、定时计算与帧发送辅助函数。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mesh_protocol::ClientFrame;
use mesh_transport::shared::WS_WRITE_TIMEOUT;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::frames::FrameSlots;

use super::ConnTiming;
use super::SessionEnd;
use super::io::{ConnIo, HeartbeatSlot, OutboundHeartbeat, OutboundRpc, Pending};
use super::probe::ReplacementTask;

pub(super) enum Beat {
    Idle {
        next: Instant,
    },
    WaitAck {
        deadline: Instant,
        expected_ts: i64,
        hb_seq: u64,
        sent_at: Instant,
        /// 排队或上次顺延时的底层写进展基准；分片持续推进时可顺延，写卡死时按期判死。
        progress_mark: Instant,
        /// 无分片进展回报时，单次在途写入最多允许顺延一次（并受底层 `WS_WRITE_TIMEOUT` 封顶）。
        stalled_extended: bool,
        /// 是否已观测到该心跳真正发上底层连接并按上线时刻起算 RTT 窗口。
        wired: bool,
    },
    /// 前后台切换、切网、休眠恢复或在途请求静默触发的主动探活：严格匹配单调标识。
    Probe {
        deadline: Instant,
        token_ts: i64,
        hb_seq: u64,
        sent_at: Instant,
        /// 排队或上次顺延时的底层写进展基准；有分片进展时按 `probe_limit` 顺延。
        progress_mark: Instant,
        /// 无分片进展回报时，单次在途写入最多按 `probe_limit` 顺延一次（并受 `WS_WRITE_TIMEOUT` 封顶）。
        stalled_extended: bool,
        /// 是否已观测到该心跳真正发上底层连接并按上线时刻起算 RTT 窗口。
        wired: bool,
        /// 唤醒/休眠恢复后的替代建连竞速触发时刻；在途静默探活或已收到确认新帧时为 `None`。
        race_at: Option<Instant>,
        /// 休眠唤醒后标记的探活起点：早于或等于该时刻到达的滞留入站帧禁止提前撤防 `race_at`。
        fresh_after: Option<Instant>,
    },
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
    if let Beat::Probe {
        fresh_after: Some(guard),
        ..
    } = beat
        && received_at <= *guard
    {
        return;
    }
    *replacement = None;
    if let Beat::Probe { race_at, .. } = beat {
        *race_at = None;
    }
}

/// 定时器到达 `deadline` 时判定心跳是否超时：
/// - 若心跳已实际写上底层连接且尚未重算 RTT，按真实上线时刻 `hb_sent_at` 给足一个窗口；
/// - 若心跳仍在写队列等待且底层分片写持续推进，按 `window.min(WS_WRITE_TIMEOUT)` 顺延；
/// - 其余情况（真正无写进展或上线后满 RTT 无回执）立即判定心跳超时。
pub(super) fn advance_beat_on_timeout(
    beat: &mut Beat,
    io: &ConnIo,
    tick: Instant,
    hb_timeout: Duration,
    probe_limit: Duration,
) -> Result<(), SessionEnd> {
    let (deadline, hb_seq, sent_at, progress_mark, stalled_extended, wired, window) = match beat {
        Beat::WaitAck {
            deadline,
            hb_seq,
            sent_at,
            progress_mark,
            stalled_extended,
            wired,
            ..
        } => (
            deadline,
            *hb_seq,
            sent_at,
            progress_mark,
            stalled_extended,
            wired,
            hb_timeout,
        ),
        Beat::Probe {
            deadline,
            hb_seq,
            sent_at,
            progress_mark,
            stalled_extended,
            wired,
            ..
        } => (
            deadline,
            *hb_seq,
            sent_at,
            progress_mark,
            stalled_extended,
            wired,
            probe_limit,
        ),
        Beat::Idle { .. } => return Ok(()),
    };
    if tick < *deadline {
        return Ok(());
    }
    if let Some(actual_sent_at) = io.hb_sent_at(hb_seq) {
        let rtt_deadline = actual_sent_at + window;
        if !*wired && rtt_deadline > tick {
            *wired = true;
            *sent_at = actual_sent_at;
            *deadline = rtt_deadline;
            return Ok(());
        }
        return Err(SessionEnd::Lost("心跳超时".into()));
    }
    // 心跳本身已出队且正在写底层通道：未被前序大帧阻塞，按 deadline 准时判死避免半开死链超时翻倍。
    if io.is_writing_hb(hb_seq) {
        return Err(SessionEnd::Lost("心跳超时".into()));
    }
    // 心跳尚未发出：只要底层写通道相对上次检查点有真实分片推进即可继续顺延；
    // 若尚未观测到分片推进但确实有单帧在写，则仅允许按 `window` 受限顺延一次且不得超过 `write_started + WS_WRITE_TIMEOUT`。
    let step_limit = window.min(WS_WRITE_TIMEOUT);
    if let Some(progress_at) = io.last_write_progress()
        && progress_at > *progress_mark
    {
        *progress_mark = progress_at;
        *stalled_extended = false;
        let next_deadline = progress_at + step_limit;
        if next_deadline > tick {
            *deadline = next_deadline;
            return Ok(());
        }
    }
    if !*stalled_extended && let Some(started_at) = io.write_started_at() {
        let cap = (tick + step_limit).min(started_at + WS_WRITE_TIMEOUT);
        if cap > tick {
            *stalled_extended = true;
            *deadline = cap;
            return Ok(());
        }
    }
    Err(SessionEnd::Lost("心跳超时".into()))
}

/// 计算下一次在途请求静默主动探活时刻（无在途请求或已在 `Probe` 时返回 `None`）。
/// 以 `last_inbound_at.max(inflight_since)` 为起点，避免空闲超过阈值后任意新 RPC 在 0ms 误触发探活。
pub(super) fn next_inflight_check_at(
    pending: &Pending,
    beat: &Beat,
    last_inbound_at: Instant,
    last_inflight_probe_at: Option<Instant>,
    timing: &ConnTiming,
) -> Option<Instant> {
    if matches!(beat, Beat::Probe { .. }) {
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
        Beat::Idle { next } => *next,
        Beat::WaitAck { deadline, .. } => *deadline,
        Beat::Probe {
            deadline, race_at, ..
        } => match race_at {
            Some(at) => (*deadline).min(*at),
            None => *deadline,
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

/// 附着指令在发送时即预建帧槽。调用方超时退出后，RPC 和它的预留槽必须一起回收。
pub(super) fn reap_abandoned(pending: &mut Pending, frames: &FrameSlots, hub: &str) {
    pending.retain(|&id, waiter| {
        if waiter.reply_tx.is_closed() {
            frames.reject(hub, id);
            return false;
        }
        true
    });
}

pub(super) fn send_heartbeat(slot: &HeartbeatSlot, ts: i64, seq: u64) -> Result<(), SessionEnd> {
    let payload = serde_json::to_vec(&ClientFrame::Heartbeat { ts })
        .map_err(|err| SessionEnd::Lost(format!("编码失败: {err}")))?;
    slot.push(OutboundHeartbeat { seq, payload })
}

pub(super) fn send_rpc(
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
