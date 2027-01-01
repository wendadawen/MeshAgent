//! 稳态「中继 → 局域网」后台探优回切状态机。
//!
//! 跨单次重连持久保存在 `ConnMachine` 上，确保：
//! 1. 低频静默探测局域网直连路由（默认 `60s`）；
//! 2. 成功回切局域网后带 `5min` 防乒乓冷却，避免临界 Wi-Fi 下频繁跳切；
//! 3. 连续探测失败时按指数退避拉长间隔（最高 `30min`）；
//! 4. 收到切网/唤醒事件立即清零失败退避。

use std::time::Duration;

use tokio::time::Instant;

use super::ConnTiming;

/// watch 版本表示前台活动，仅真实切网递增网络代。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WakeSignal {
    pub net_seq: u64,
}

impl WakeSignal {
    pub(crate) fn bump_network(&mut self) {
        self.net_seq = self.net_seq.wrapping_add(1);
    }
}

/// 连续探优失败后响应唤醒重置退避的最小节流间隔，防止高频 `wake_active()` 击穿指数退避。
const WAKE_RESET_THROTTLE: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub(super) struct SwitchbackState {
    degraded_until: Option<Instant>,
    early_failures: u32,
    /// 最近一次回切局域网后的防乒乓冷却截止时刻。
    cooldown_until: Option<Instant>,
    /// 连续 LAN 探测失败次数（用于指数退避）。
    failures: u32,
    /// 下一次允许发起后台 LAN 探优的时间戳（仅当前处于 Relay 稳态时为 `Some`）。
    next_probe_at: Option<Instant>,
    /// 最近一次真正清零失败退避的唤醒时刻，用于节流高频唤醒风暴。
    last_wake_reset: Option<Instant>,
}

impl SwitchbackState {
    pub(super) fn prefer_relay(&self) -> bool {
        self.degraded_until
            .is_some_and(|until| Instant::now() < until)
    }
    pub(super) fn degrade(&mut self, timing: &ConnTiming) {
        let wait = super::session::next_lan_degrade_cooldown(
            timing.lan_degrade_cooldown,
            self.early_failures,
        );
        self.early_failures = self.early_failures.saturating_add(1);
        self.degraded_until = Some(Instant::now() + wait);
    }
    pub(super) fn clear_degradation(&mut self) {
        self.early_failures = 0;
        self.degraded_until = None;
    }
    /// 刚进入 `Relay` 稳态：按当前退避间隔与防乒乓冷却排定下次探优时间。
    pub(super) fn on_entered_relay(&mut self, now: Instant, timing: &ConnTiming) {
        let wait = self.current_backoff(timing);
        let due = now + wait;
        self.next_probe_at = Some(self.apply_cooldown(due));
    }

    /// 刚进入 `Lan` 稳态：停用探优定时器并清零失败计数。
    pub(super) fn on_entered_lan(&mut self) {
        self.failures = 0;
        self.next_probe_at = None;
    }

    /// 后台探优成功并无缝回切至 `Lan`：开启 `5min` 防乒乓冷却。
    pub(super) fn on_switched_to_lan(&mut self, now: Instant, timing: &ConnTiming) {
        self.failures = 0;
        self.next_probe_at = None;
        self.cooldown_until = Some(now + timing.switchback_cooldown);
    }

    /// 后台 LAN 探优失败：累加失败计数并按指数退避延后（最高 `30min`）。
    pub(super) fn on_probe_failed(&mut self, now: Instant, timing: &ConnTiming) {
        self.failures = self.failures.saturating_add(1);
        let wait = self.current_backoff(timing);
        let due = now + wait;
        self.next_probe_at = Some(self.apply_cooldown(due));
    }

    /// 收到前台切回唤醒事件：节流清零失败退避（仍受防乒乓冷却与 30s 节流窗口约束）。
    pub(super) fn on_wake(&mut self, now: Instant) {
        if self
            .last_wake_reset
            .is_some_and(|prev| now.saturating_duration_since(prev) < WAKE_RESET_THROTTLE)
        {
            return;
        }
        self.last_wake_reset = Some(now);
        self.failures = 0;
        if self.next_probe_at.is_some() {
            self.next_probe_at = Some(self.apply_cooldown(now));
        }
    }

    /// 收到操作系统真实切网事件（如 5G 切回 Wi-Fi）：绕过 30s 前台节流与旧网络防乒乓冷却，立即安排局域网探优。
    pub(super) fn on_network_changed(&mut self, now: Instant) {
        self.clear_degradation();
        self.failures = 0;
        self.cooldown_until = None;
        self.last_wake_reset = None;
        if self.next_probe_at.is_some() {
            self.next_probe_at = Some(now);
        }
    }

    /// 收到 Hub 最新局域网地址更新：清空旧网络的防乒乓冷却与失败退避，立即安排一轮局域网直连探优。
    pub(super) fn on_lan_urls_updated(&mut self, now: Instant) {
        self.clear_degradation();
        self.failures = 0;
        self.cooldown_until = None;
        self.last_wake_reset = None;
        if self.next_probe_at.is_some() {
            self.next_probe_at = Some(now + Duration::from_millis(150));
        }
    }

    /// 返回当前下一次允许启动后台 LAN 探测的时刻。
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.next_probe_at.map(|due| {
            self.apply_cooldown(due)
                .max(self.degraded_until.unwrap_or(due))
        })
    }

    #[cfg(test)]
    pub(super) fn failures(&self) -> u32 {
        self.failures
    }

    fn current_backoff(&self, timing: &ConnTiming) -> Duration {
        let base = timing.switchback_interval;
        let max = timing.switchback_backoff_max;
        if base.is_zero() || max.is_zero() {
            return Duration::ZERO;
        }
        let shift = self.failures.min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        match base.checked_mul(factor) {
            Some(dur) => dur.min(max),
            None => max,
        }
    }

    fn apply_cooldown(&self, due: Instant) -> Instant {
        match self.cooldown_until {
            Some(until) => due.max(until),
            None => due,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing() -> ConnTiming {
        ConnTiming::default()
    }

    #[test]
    fn failure_backoff_grows_exponentially_and_caps_at_30min() {
        let t = timing();
        let base = Instant::now();
        let mut state = SwitchbackState::default();
        state.on_entered_relay(base, &t);
        assert_eq!(state.next_due(), Some(base + Duration::from_secs(60)));

        let expected_secs = [120, 240, 480, 960, 1800, 1800];
        let mut now = base;
        for secs in expected_secs {
            now += Duration::from_secs(1);
            state.on_probe_failed(now, &t);
            assert_eq!(state.next_due(), Some(now + Duration::from_secs(secs)));
        }
        assert_eq!(state.failures(), 6);
    }

    #[test]
    fn wake_clears_failure_backoff_immediately() {
        let t = timing();
        let base = Instant::now();
        let mut state = SwitchbackState::default();
        state.on_entered_relay(base, &t);
        for _ in 0..5 {
            state.on_probe_failed(base, &t);
        }
        assert_eq!(state.next_due(), Some(base + Duration::from_secs(1800)));

        let wake_at = base + Duration::from_secs(10);
        state.on_wake(wake_at);
        assert_eq!(state.failures(), 0);
        assert_eq!(state.next_due(), Some(wake_at));
    }

    #[test]
    fn switchback_cooldown_blocks_ping_pong_even_across_reconnect_and_wake() {
        let t = timing();
        let base = Instant::now();
        let mut state = SwitchbackState::default();
        state.on_switched_to_lan(base, &t);
        let cooldown_end = base + Duration::from_secs(300);

        // 10s 后弱网回落到 Relay，即使间隔 60s 到了也必须等到 5min 冷却结束。
        let back_to_relay = base + Duration::from_secs(10);
        state.on_entered_relay(back_to_relay, &t);
        assert_eq!(state.next_due(), Some(cooldown_end));

        // 冷却期内唤醒只清零失败计数，不击穿防乒乓冷却。
        let wake_at = base + Duration::from_secs(20);
        state.on_wake(wake_at);
        assert_eq!(state.failures(), 0);
        assert_eq!(state.next_due(), Some(cooldown_end));

        // 冷却结束后唤醒立即允许探优。
        let after_cooldown = cooldown_end + Duration::from_secs(1);
        state.on_wake(after_cooldown);
        assert_eq!(state.next_due(), Some(after_cooldown));

        // 收到 Hub 新局域网 IP 时必须穿透旧网络防乒乓冷却与失败退避，立即安排短延迟探优。
        state.on_switched_to_lan(after_cooldown, &t);
        state.on_entered_relay(after_cooldown + Duration::from_secs(5), &t);
        state.on_probe_failed(after_cooldown + Duration::from_secs(6), &t);
        let updated_at = after_cooldown + Duration::from_secs(7);
        state.on_lan_urls_updated(updated_at);
        assert_eq!(state.failures(), 0);
        assert_eq!(
            state.next_due(),
            Some(updated_at + Duration::from_millis(150))
        );
    }

    #[test]
    fn network_change_bypasses_soft_wake_throttle_and_old_cooldown() {
        let t = timing();
        let base = Instant::now();
        let mut state = SwitchbackState::default();
        // 先处于旧 Wi-Fi 回切后的 5min 冷却期，再进入 Relay 并触发前台软唤醒占掉 30s 节流槽。
        state.on_switched_to_lan(base, &t);
        state.on_entered_relay(base + Duration::from_secs(5), &t);
        state.on_wake(base + Duration::from_secs(10));
        state.on_probe_failed(base + Duration::from_secs(11), &t);
        state.on_probe_failed(base + Duration::from_secs(12), &t);
        assert_eq!(state.failures(), 2);

        // 仅 3 秒后发生真实切网（如 5G 切回 Wi-Fi）：不得被 30s 前台节流或旧 5min 冷却吞掉。
        let net_change_at = base + Duration::from_secs(15);
        state.on_network_changed(net_change_at);
        assert_eq!(state.failures(), 0);
        assert_eq!(state.next_due(), Some(net_change_at));
    }
}
