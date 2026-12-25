//! 网页实况自适应帧窗、去重、AI 光标提取与会话标签配额回收。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use mesh_protocol::{CdpTargetInfo, WebPointerAction};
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

/// 会话级标签复用与 LRU 配额回收器（彻底杜绝新标签页无限堆积，并精确隔离冷启动空白占位页）。
#[derive(Debug, Default)]
pub struct SessionTabQuota {
    tabs: HashMap<String, TabMeta>,
    /// Chrome 冷启动自带、尚未被任何会话认领的初始 `about:blank` 占位页 ID。
    boot_blanks: HashSet<String>,
}

impl SessionTabQuota {
    pub fn record_tab(&mut self, target_id: &str, owner_session_id: &str, now_ms: u64) {
        self.boot_blanks.remove(target_id);
        self.tabs.insert(
            target_id.to_owned(),
            TabMeta {
                owner_session_id: owner_session_id.to_owned(),
                last_used_ms: now_ms,
            },
        );
    }

    /// 标记新拉起 Chrome 实例初始自带的无归属空白占位页（绝不向会话暴露，仅按需认领或随首张真页创建后静默回收）。
    pub fn mark_boot_blanks(&mut self, live_targets: &[CdpTargetInfo]) {
        for t in live_targets {
            if is_blank_tab_url(&t.url) {
                self.mark_boot_blank_id(&t.id);
            }
        }
    }

    pub fn mark_boot_blank_id(&mut self, target_id: &str) {
        if !target_id.is_empty() && self.owner_of(target_id).is_none_or(str::is_empty) {
            self.boot_blanks.insert(target_id.to_owned());
        }
    }

    pub fn is_unowned_boot_blank(&self, target_id: &str) -> bool {
        self.boot_blanks.contains(target_id) && self.owner_of(target_id).is_none_or(str::is_empty)
    }

    pub fn has_unowned_boot_blanks(&self) -> bool {
        self.boot_blanks
            .iter()
            .any(|id| self.owner_of(id).is_none_or(str::is_empty))
    }

    /// 判断存活页面中是否还存在真实标签（过滤掉未认领的冷启动空白占位页，确保零真页时正常触发自动退出）。
    pub fn has_real_tabs(&self, live_targets: &[CdpTargetInfo]) -> bool {
        live_targets
            .iter()
            .any(|t| !self.is_unowned_boot_blank(&t.id))
    }

    /// 收集可静默回收的残留冷启动空白占位页（排除刚创建的新页与活跃附着流，绝不误伤并发在途的 `Target.createTarget`）。
    pub fn unowned_boot_blank_ids(
        &self,
        live_targets: &[CdpTargetInfo],
        exclude_id: &str,
        protected: &HashSet<String>,
    ) -> Vec<String> {
        let max_close = live_targets.len().saturating_sub(1);
        live_targets
            .iter()
            .filter(|t| {
                t.id != exclude_id
                    && !protected.contains(&t.id)
                    && is_blank_tab_url(&t.url)
                    && self.is_unowned_boot_blank(&t.id)
            })
            .take(max_close)
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn touch_tab(&mut self, target_id: &str, now_ms: u64) {
        if let Some(meta) = self.tabs.get_mut(target_id) {
            meta.last_used_ms = now_ms;
        }
    }

    /// 摘除标签记录并返回其非空归属根会话 ID。
    pub fn remove_tab_returning_owner(&mut self, target_id: &str) -> Option<String> {
        self.boot_blanks.remove(target_id);
        self.tabs
            .remove(target_id)
            .map(|m| m.owner_session_id)
            .filter(|owner| !owner.is_empty())
    }

    pub fn remove_tab(&mut self, target_id: &str) {
        let _ = self.remove_tab_returning_owner(target_id);
    }

    /// 取出并删除指定根会话持有的全部标签 ID（用于会话归档与单会话一键清空时真实关闭 Chrome 页面）。
    pub fn take_session_tabs(&mut self, owner_session_id: &str) -> Vec<String> {
        if owner_session_id.is_empty() {
            return Vec::new();
        }
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|(_, meta)| meta.owner_session_id == owner_session_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.tabs.remove(id);
            self.boot_blanks.remove(id);
        }
        ids
    }

    /// 会话归档时清理该会话在配额账本中的所有登记记录。
    #[cfg(test)]
    pub fn remove_session(&mut self, owner_session_id: &str) {
        let _ = self.take_session_tabs(owner_session_id);
    }

    /// 浏览器退出或重置时清空全部配额账本与冷启动占位标记。
    pub fn clear(&mut self) {
        self.tabs.clear();
        self.boot_blanks.clear();
    }

    pub fn owner_of(&self, target_id: &str) -> Option<&str> {
        self.tabs
            .get(target_id)
            .map(|m| m.owner_session_id.as_str())
    }

    /// 若 `opener_id` 已有明确归属且 `target_id` 尚未归属其他会话，则继承登记归属（用于 `window.open`/`target="_blank"`）。
    pub fn try_inherit_owner(
        &mut self,
        target_id: &str,
        opener_id: &str,
        now_ms: u64,
    ) -> Option<String> {
        if target_id.is_empty() || opener_id.is_empty() {
            return None;
        }
        let opener_owner = self
            .owner_of(opener_id)
            .filter(|owner| !owner.is_empty())?
            .to_owned();
        match self.owner_of(target_id) {
            Some(existing) if !existing.is_empty() => Some(existing.to_owned()),
            _ => {
                self.record_tab(target_id, &opener_owner, now_ms);
                Some(opener_owner)
            }
        }
    }

    /// 检查除 `owner_session_id` 外是否还有其他会话持有受管标签页。
    pub fn has_other_owner_tabs(&self, owner_session_id: &str) -> bool {
        self.tabs
            .values()
            .any(|m| !m.owner_session_id.is_empty() && m.owner_session_id != owner_session_id)
    }

    pub fn prune_missing(&mut self, live_targets: &[CdpTargetInfo]) {
        let live: HashSet<&str> = live_targets.iter().map(|t| t.id.as_str()).collect();
        self.tabs.retain(|id, _| live.contains(id.as_str()));
        self.boot_blanks.retain(|id| live.contains(id.as_str()));
    }

    /// 查找同会话可复用的空闲空白标签：优先复用本会话已有空白页，其次认领已知冷启动空白占位页，
    /// 绝不误抢其他会话并发在途的 `Target.createTarget` 或健康探活页。
    pub fn find_reusable_blank(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
    ) -> Option<CdpTargetInfo> {
        if !owner_session_id.is_empty()
            && let Some(own) = live_targets.iter().find(|t| {
                is_blank_tab_url(&t.url) && self.owner_of(&t.id) == Some(owner_session_id)
            })
        {
            return Some(own.clone());
        }
        live_targets
            .iter()
            .find(|t| is_blank_tab_url(&t.url) && self.is_unowned_boot_blank(&t.id))
            .cloned()
    }

    /// 打开新标签前检查配额：若可复用空白页则立即登记/刷新归属并返回；否则按 `(len + 1) - MAX` 计算待回收最久未用空闲标签。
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
            if !owner_session_id.is_empty() {
                self.record_tab(&reused.id, owner_session_id, now_ms);
            } else {
                self.touch_tab(&reused.id, now_ms);
            }
            return (Some(reused), Vec::new());
        }
        let evict_ids =
            self.eviction_candidates_for_add(owner_session_id, live_targets, active_target_ids, 1);
        (None, evict_ids)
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
