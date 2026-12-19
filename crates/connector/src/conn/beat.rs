//! 心跳状态机、探活节流、定时计算与帧发送辅助函数。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mesh_protocol::ClientFrame;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::frames::FrameSlots;

use super::ConnTiming;
use super::SessionEnd;
use super::io::{OutboundHeartbeat, OutboundRpc, Pending};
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
        /// 若大消息写队列尚未轮到发送该心跳，允许顺延一次周期（底层仍有单帧 15s 超时兜底）。
        extended: bool,
    },
    /// 前后台切换、切网、休眠恢复或在途请求静默触发的主动探活：严格匹配单调标识。
    Probe {
        deadline: Instant,
        token_ts: i64,
        hb_seq: u64,
        sent_at: Instant,
        /// 若大消息写队列尚未轮到发送该探活心跳，允许顺延一次周期（底层仍有单帧 15s 超时兜底）。
        extended: bool,
        /// 唤醒/休眠恢复后的替代建连竞速触发时刻；在途静默探活或已收到下行帧时为 `None`。
        race_at: Option<Instant>,
    },
}

/// 收到任意下行帧时取消后台替代建连竞速（保持 `Beat::Probe` 等待匹配 Pong）。
pub(super) fn disarm_probe_race(beat: &mut Beat, replacement: &mut Option<ReplacementTask>) {
    *replacement = None;
    if let Beat::Probe { race_at, .. } = beat {
        *race_at = None;
    }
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

pub(super) fn send_heartbeat(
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
