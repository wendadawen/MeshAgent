//! 网页实况自适应帧窗、去重、显式人机控制权锁、AI 光标提取与会话标签配额回收。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::{CdpTargetInfo, WebControlHolder, WebControlState, WebPointerAction};
use serde_json::{Value, json};
use tokio::time::Instant;

/// 局域网 / 本机低延迟阈值（RTT ≤ 33ms 连续 2 帧即判定为快链路并放宽在途帧窗）。
pub const FAST_LINK_RTT_MS: u64 = 33;
/// 弱网 / 中继高延迟阈值（RTT > 120ms 连续 2 帧即收敛到 1 帧在途并降低画质）。
pub const SLOW_LINK_RTT_MS: u64 = 120;
/// 自适应在途帧窗下限与上限。
pub const MIN_FRAMES_IN_FLIGHT: usize = 1;
pub const MAX_FRAMES_IN_FLIGHT: usize = 6;
/// 在途帧等待确认超时：超出自动回收槽位，防止丢包或断帧死锁推流。
const IN_FLIGHT_EXPIRE: Duration = Duration::from_secs(2);
/// 单个会话默认允许保留的最大标签数量。
pub const MAX_TABS_PER_SESSION: usize = 8;
/// 整台 Hub 默认允许保留的最大托管浏览器标签数量。
pub const MAX_TABS_GLOBAL: usize = 32;
/// 人工接管期间对 AI 写操作返回的统一提示。
pub const HUMAN_LOCK_DENIED_MSG: &str = "用户正在亲自操作网页，请等待交还控制权后再继续写操作";

/// 基于客户端 ACK RTT 动态调节的在途帧窗（1–6 帧）与 JPEG 质量档位。
#[derive(Debug, Clone)]
pub struct AdaptiveFrameWindow {
    window: usize,
    fast_streak: u8,
    slow_streak: u8,
    last_rtt_ms: Option<u64>,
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
            last_rtt_ms: None,
            in_flight: VecDeque::new(),
        }
    }

    pub fn window(&self) -> usize {
        self.window
    }

    #[cfg(test)]
    pub fn last_rtt_ms(&self) -> Option<u64> {
        self.last_rtt_ms
    }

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

    /// 累积确认：移除 `id <= frame_id` 的全部在途记录，避免单槽覆盖跳帧后旧 ID 残留触发 2s 假死。
    pub fn on_ack(&mut self, frame_id: u64, now: Instant) -> Option<u64> {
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
        self.last_rtt_ms = Some(rtt_ms);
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

/// 显式人机控制权锁表（按根会话 ID 隔离，父子会话共享锁状态）。
#[derive(Clone, Default)]
pub struct WebControlRegistry {
    inner: Arc<Mutex<HashMap<String, WebControlState>>>,
}

impl WebControlRegistry {
    pub fn get(&self, session_id: &str) -> WebControlState {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(session_id)
            .cloned()
            .unwrap_or_else(|| WebControlState {
                session_id: session_id.to_owned(),
                holder: WebControlHolder::Ai,
                updated_at: 0,
                reason: None,
            })
    }

    pub fn set(&self, session_id: &str, holder: WebControlHolder) -> WebControlState {
        let reason = match holder {
            WebControlHolder::Human => Some(HUMAN_LOCK_DENIED_MSG.to_owned()),
            WebControlHolder::Ai => None,
        };
        let state = WebControlState {
            session_id: session_id.to_owned(),
            holder,
            updated_at: Utc::now().timestamp_millis(),
            reason,
        };
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned(), state.clone());
        state
    }

    pub fn is_human_locked(&self, session_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .is_some_and(|s| s.holder == WebControlHolder::Human)
    }

    /// 是否存在任意会话当前持有人机控制权锁（用于跨会话保护 `Browser.close` 等全局写操作）。
    pub fn has_any_human_lock(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|s| s.holder == WebControlHolder::Human)
    }

    pub fn remove(&self, session_id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

/// 严格只读 CDP 方法白名单：人工接管期间仅放行明确无副作用的观察/订阅方法；
/// `Runtime.evaluate` / `Runtime.callFunctionOn` / `Target.sendMessageToTarget` /
/// Cookie/Storage 写操作及 `Browser.close` 等一律拒绝。
pub fn is_cdp_readonly_method(method: &str) -> bool {
    matches!(
        method,
        "Page.enable"
            | "Page.captureScreenshot"
            | "Page.getFrameTree"
            | "Page.getNavigationHistory"
            | "Page.getLayoutMetrics"
            | "Page.getResourceTree"
            | "Page.getResourceContent"
            | "DOM.enable"
            | "DOM.getDocument"
            | "DOM.describeNode"
            | "DOM.getOuterHTML"
            | "DOM.getBoxModel"
            | "DOM.getContentQuads"
            | "DOM.querySelector"
            | "DOM.querySelectorAll"
            | "DOM.getAttributes"
            | "DOM.resolveNode"
            | "DOM.requestChildNodes"
            | "Accessibility.enable"
            | "Accessibility.getFullAXTree"
            | "Accessibility.getPartialAXTree"
            | "Accessibility.getRootAXNode"
            | "Accessibility.getChildAXNodes"
            | "Accessibility.queryAXTree"
            | "Target.getTargets"
            | "Target.getTargetInfo"
            | "Target.attachToTarget"
            | "Target.detachFromTarget"
            | "Target.setDiscoverTargets"
            | "Target.setAutoAttach"
            | "Runtime.enable"
            | "Runtime.getProperties"
            | "Runtime.releaseObject"
            | "Runtime.releaseObjectGroup"
            | "Console.enable"
            | "Log.enable"
            | "Network.enable"
            | "Network.getResponseBody"
            | "Browser.getVersion"
            | "CSS.enable"
            | "CSS.getComputedStyleForNode"
            | "CSS.getMatchedStylesForNode"
    )
}

/// 判定某条 CDP 方法在人工接管期间是否必须被拦截（默认拒绝，仅放行只读白名单）。
pub fn is_cdp_write_method(method: &str) -> bool {
    !is_cdp_readonly_method(method)
}

/// 构造返回给被锁拦截的 MCP/CDP 代理客户端的结构化错误帧。
pub fn human_lock_error_response(id: Option<&Value>, session_id: Option<&Value>) -> Value {
    let mut err = json!({
        "id": id.cloned().unwrap_or(Value::Null),
        "error": {
            "code": -32000,
            "message": HUMAN_LOCK_DENIED_MSG,
            "data": { "reason": "human_control_locked" }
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

/// 判断 URL 是否为空白可复用新标签。
pub fn is_blank_tab_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty()
        || trimmed == "about:blank"
        || trimmed.starts_with("chrome://newtab")
        || trimmed.starts_with("edge://newtab")
}

#[derive(Debug, Clone)]
struct TabMeta {
    owner_session_id: String,
    last_used_ms: u64,
}

/// 会话级标签复用与 LRU 配额回收器（彻底杜绝新标签页无限堆积）。
#[derive(Debug, Default)]
pub struct SessionTabQuota {
    tabs: HashMap<String, TabMeta>,
}

impl SessionTabQuota {
    pub fn record_tab(&mut self, target_id: &str, owner_session_id: &str, now_ms: u64) {
        self.tabs.insert(
            target_id.to_owned(),
            TabMeta {
                owner_session_id: owner_session_id.to_owned(),
                last_used_ms: now_ms,
            },
        );
    }

    pub fn touch_tab(&mut self, target_id: &str, now_ms: u64) {
        if let Some(meta) = self.tabs.get_mut(target_id) {
            meta.last_used_ms = now_ms;
        }
    }

    pub fn remove_tab(&mut self, target_id: &str) {
        self.tabs.remove(target_id);
    }

    /// 会话归档时清理该会话在配额账本中的所有登记记录。
    pub fn remove_session(&mut self, owner_session_id: &str) {
        self.tabs
            .retain(|_, meta| meta.owner_session_id != owner_session_id);
    }

    /// 浏览器退出或重置时清空全部配额账本。
    pub fn clear(&mut self) {
        self.tabs.clear();
    }

    pub fn owner_of(&self, target_id: &str) -> Option<&str> {
        self.tabs
            .get(target_id)
            .map(|m| m.owner_session_id.as_str())
    }

    pub fn prune_missing(&mut self, live_targets: &[CdpTargetInfo]) {
        let live: HashSet<&str> = live_targets.iter().map(|t| t.id.as_str()).collect();
        self.tabs.retain(|id, _| live.contains(id.as_str()));
    }

    /// 查找同会话可复用的空闲空白标签（打开空白页优先复用已有空白页）。
    pub fn find_reusable_blank(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
    ) -> Option<CdpTargetInfo> {
        live_targets
            .iter()
            .find(|t| {
                is_blank_tab_url(&t.url)
                    && self.tabs.get(&t.id).is_none_or(|m| {
                        m.owner_session_id == owner_session_id || m.owner_session_id.is_empty()
                    })
            })
            .cloned()
    }

    /// 打开新标签前检查配额：若可复用空白页则直接返回；否则按 `(len + 1) - MAX` 计算待回收最久未用空闲标签。
    /// 调用方须在 `cdp_close_tab` 成功后调用 `remove_tab`，避免关页失败导致账本提前丢失。
    pub(crate) fn cdp_new_tab_quota_prepare(
        &mut self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        active_target_ids: &HashSet<String>,
        url_is_none: bool,
        now_ms: u64,
    ) -> (Option<CdpTargetInfo>, Vec<String>) {
        self.prune_missing(live_targets);
        if url_is_none
            && let Some(reused) = self.find_reusable_blank(owner_session_id, live_targets)
        {
            self.touch_tab(&reused.id, now_ms);
            return (Some(reused), Vec::new());
        }
        let evict_ids =
            self.eviction_candidates_for_add(owner_session_id, live_targets, active_target_ids, 1);
        (None, evict_ids)
    }

    pub fn eviction_candidates(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        active_target_ids: &HashSet<String>,
    ) -> Vec<String> {
        self.eviction_candidates_for_add(owner_session_id, live_targets, active_target_ids, 0)
    }

    pub fn eviction_candidates_for_add(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        active_target_ids: &HashSet<String>,
        incoming: usize,
    ) -> Vec<String> {
        let session_tabs: Vec<&CdpTargetInfo> = live_targets
            .iter()
            .filter(|t| {
                self.tabs
                    .get(&t.id)
                    .is_some_and(|m| m.owner_session_id == owner_session_id)
            })
            .collect();
        let mut to_evict = Vec::new();
        let session_over = session_tabs
            .len()
            .saturating_add(incoming)
            .saturating_sub(MAX_TABS_PER_SESSION);
        if session_over > 0 {
            let mut candidates: Vec<(&str, u64)> = session_tabs
                .iter()
                .filter(|t| !active_target_ids.contains(&t.id))
                .map(|t| {
                    let ts = self.tabs.get(&t.id).map_or(0, |m| m.last_used_ms);
                    (t.id.as_str(), ts)
                })
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);
            for (id, _) in candidates.into_iter().take(session_over) {
                to_evict.push(id.to_owned());
            }
        }
        let remaining_global = live_targets.len().saturating_sub(to_evict.len());
        let global_over = remaining_global
            .saturating_add(incoming)
            .saturating_sub(MAX_TABS_GLOBAL);
        if global_over > 0 {
            let mut candidates: Vec<(&str, u64)> = live_targets
                .iter()
                .filter(|t| {
                    !active_target_ids.contains(&t.id) && !to_evict.iter().any(|e| e == &t.id)
                })
                .map(|t| {
                    let ts = self.tabs.get(&t.id).map_or(0, |m| m.last_used_ms);
                    (t.id.as_str(), ts)
                })
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);
            for (id, _) in candidates.into_iter().take(global_over) {
                to_evict.push(id.to_owned());
            }
        }
        to_evict
    }
}

#[cfg(test)]
#[path = "web_control_tests.rs"]
mod tests;
