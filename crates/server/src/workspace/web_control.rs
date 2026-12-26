//! 网页实况自适应帧窗、去重、AI 光标提取与会话标签配额回收。

use std::collections::VecDeque;
use std::time::Duration;

use mesh_protocol::WebPointerAction;
use serde_json::{Value, json};
use tokio::time::Instant;

#[path = "web_quota.rs"]
mod quota;
#[cfg(test)]
pub use quota::{MAX_TABS_GLOBAL, MAX_TABS_PER_SESSION};
pub use quota::{MAX_TRACKED_BROWSER_CONTEXTS, SessionTabQuota, is_blank_tab_url};

/// 局域网 / 本机低延迟阈值（RTT ≤ 33ms 连续 2 帧即判定为快链路并放宽在途帧窗）。
pub const FAST_LINK_RTT_MS: u64 = 33;
/// 弱网 / 中继高延迟阈值（RTT > 120ms 连续 2 帧即收敛到 1 帧在途并降低画质）。
pub const SLOW_LINK_RTT_MS: u64 = 120;
/// 自适应在途帧窗下限与上限。
pub const MIN_FRAMES_IN_FLIGHT: usize = 1;
pub const MAX_FRAMES_IN_FLIGHT: usize = 6;
/// 在途帧等待确认超时：超出自动回收槽位，防止丢包或断帧死锁推流。
const IN_FLIGHT_EXPIRE: Duration = Duration::from_secs(2);

/// 基于客户端 ACK RTT 动态调节的在途帧窗（1–6 帧）与 JPEG 质量档位。
#[derive(Debug, Clone)]
pub struct AdaptiveFrameWindow {
    window: usize,
    fast_streak: u8,
    slow_streak: u8,
    in_flight: VecDeque<(u64, Instant)>,
}

impl Default for AdaptiveFrameWindow {
    fn default() -> Self {
        Self::new(2)
    }
}

impl AdaptiveFrameWindow {
    pub fn new(initial: usize) -> Self {
        Self {
            window: initial.clamp(MIN_FRAMES_IN_FLIGHT, MAX_FRAMES_IN_FLIGHT),
            fast_streak: 0,
            slow_streak: 0,
            in_flight: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn window(&self) -> usize {
        self.window
    }

    #[cfg(test)]
    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    /// 根据当前链路窗口返回建议的实时推流 JPEG 质量。
    pub fn target_jpeg_quality(&self) -> u8 {
        match self.window {
            5..=MAX_FRAMES_IN_FLIGHT => 68,
            3..=4 => 64,
            2 => 58,
            _ => 46,
        }
    }

    /// 根据当前链路窗口返回建议的最小推帧间隔（快链路 ~30fps，弱网 ~10fps）。
    pub fn min_frame_interval(&self) -> Duration {
        match self.window {
            5..=MAX_FRAMES_IN_FLIGHT => Duration::from_millis(33),
            3..=4 => Duration::from_millis(50),
            2 => Duration::from_millis(66),
            _ => Duration::from_millis(100),
        }
    }

    pub fn prune_expired(&mut self, now: Instant) {
        while let Some((_, sent_at)) = self.in_flight.front() {
            if now.saturating_duration_since(*sent_at) >= IN_FLIGHT_EXPIRE {
                self.in_flight.pop_front();
                self.record_rtt_ms(IN_FLIGHT_EXPIRE.as_millis() as u64);
            } else {
                break;
            }
        }
    }

    pub fn can_send(&mut self, now: Instant) -> bool {
        self.prune_expired(now);
        self.in_flight.len() < self.window
    }

    pub fn on_send(&mut self, frame_id: u64, now: Instant) {
        self.prune_expired(now);
        self.in_flight.push_back((frame_id, now));
    }

    /// 累积确认：仅接受已发出范围内的 `frame_id`（拒绝越界/伪造 `u64::MAX` 绕过背压），
    /// 并移除 `id <= frame_id` 的全部在途记录以避免单槽覆盖跳帧后旧 ID 残留。
    pub fn on_ack(&mut self, frame_id: u64, now: Instant) -> Option<u64> {
        if self
            .in_flight
            .back()
            .is_none_or(|&(max_id, _)| frame_id > max_id)
        {
            return None;
        }
        let mut acked_rtt = None;
        while let Some(&(id, sent_at)) = self.in_flight.front() {
            if id > frame_id {
                break;
            }
            self.in_flight.pop_front();
            if id == frame_id {
                let rtt_ms = now.saturating_duration_since(sent_at).as_millis() as u64;
                self.record_rtt_ms(rtt_ms);
                acked_rtt = Some(rtt_ms);
            }
        }
        acked_rtt
    }

    /// 当未送达帧在单槽缓冲区被更新帧覆盖时立即撤销其在途占位，避免 2s 超时误判弱网。
    pub fn cancel_in_flight(&mut self, frame_id: u64) {
        if let Some(pos) = self.in_flight.iter().position(|(id, _)| *id == frame_id) {
            self.in_flight.remove(pos);
        }
    }

    /// 直接喂入一次 RTT 采样（毫秒），便于根据真实往返时间扩窗或缩窗。
    pub fn record_rtt_ms(&mut self, rtt_ms: u64) {
        if rtt_ms <= FAST_LINK_RTT_MS {
            self.slow_streak = 0;
            self.fast_streak = self.fast_streak.saturating_add(1);
            if self.fast_streak >= 2 {
                self.fast_streak = 0;
                self.window = (self.window + 1).min(MAX_FRAMES_IN_FLIGHT);
            }
        } else if rtt_ms > SLOW_LINK_RTT_MS {
            self.fast_streak = 0;
            self.slow_streak = self.slow_streak.saturating_add(1);
            if self.slow_streak >= 2 {
                self.slow_streak = 0;
                self.window = MIN_FRAMES_IN_FLIGHT;
            } else {
                self.window = self.window.saturating_sub(1).max(MIN_FRAMES_IN_FLIGHT);
            }
        } else {
            self.fast_streak = 0;
            self.slow_streak = 0;
        }
    }

    pub fn reset_in_flight(&mut self) {
        self.in_flight.clear();
    }
}

/// 轻量帧内容去重（长度 + FNV-1a 64-bit 哈希，避免静态页重复编码推流）。
#[derive(Debug, Default)]
pub struct FrameDedup {
    last: Option<(usize, u64)>,
}

impl FrameDedup {
    pub fn is_duplicate(&mut self, data: &str) -> bool {
        let sig = (data.len(), fnv1a_64(data.as_bytes()));
        if self.last == Some(sig) {
            return true;
        }
        self.last = Some(sig);
        false
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// 构造标准 CDP `-32000` JSON-RPC 错误帧（供 CDP 代理统一复用）。
pub fn cdp_error_response(
    id: Option<&Value>,
    session_id: Option<&Value>,
    message: &str,
    reason: &str,
) -> Value {
    let mut err = json!({
        "id": id.cloned().unwrap_or(Value::Null),
        "error": {
            "code": -32000,
            "message": message,
            "data": { "reason": reason }
        }
    });
    if let Some(sid) = session_id {
        err["sessionId"] = sid.clone();
    }
    err
}

/// 从 CDP 输入指令中提取 AI 光标坐标与动作类型，用于客户端绘制短暂 `160ms` 光标波纹。
pub fn extract_agent_pointer(method: &str, params: &Value) -> Option<(i32, i32, WebPointerAction)> {
    match method {
        "Input.dispatchMouseEvent" => {
            let kind = params.get("type").and_then(Value::as_str)?;
            let x = params.get("x").and_then(Value::as_f64)?.round() as i32;
            let y = params.get("y").and_then(Value::as_f64)?.round() as i32;
            let action = match kind {
                "mousePressed" => WebPointerAction::Click,
                "mouseMoved" => WebPointerAction::Move,
                _ => return None,
            };
            Some((x, y, action))
        }
        "Input.dispatchTouchEvent" => {
            let kind = params.get("type").and_then(Value::as_str)?;
            let first = params
                .get("touchPoints")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())?;
            let x = first.get("x").and_then(Value::as_f64)?.round() as i32;
            let y = first.get("y").and_then(Value::as_f64)?.round() as i32;
            let action = match kind {
                "touchStart" => WebPointerAction::Click,
                "touchMove" => WebPointerAction::Move,
                _ => return None,
            };
            Some((x, y, action))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "web_control_tests.rs"]
mod tests;
