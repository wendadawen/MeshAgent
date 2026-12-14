//! 后台定时器的墙钟时间源：以绝对 `fire_at`（毫秒）分段等待，系统休眠或校时后最多滞后一个分段。

use std::time::Duration;

/// 单段最长等待：每段醒来按墙钟重新判定剩余时间，限制休眠/校时造成的最大偏差。
pub(super) const MAX_TIMER_SEGMENT: Duration = Duration::from_secs(30);

/// 当前墙钟毫秒时间戳。
#[cfg(not(test))]
pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 测试下以首次调用时的墙钟为锚点，叠加 tokio 时钟位移，使暂停时间的单测可确定性推进。
#[cfg(test)]
pub(super) fn now_ms() -> i64 {
    use std::sync::OnceLock;
    static ANCHOR: OnceLock<(std::time::Instant, i64)> = OnceLock::new();
    let (base, wall) = ANCHOR.get_or_init(|| {
        (
            std::time::Instant::now(),
            chrono::Utc::now().timestamp_millis(),
        )
    });
    let elapsed = tokio::time::Instant::now()
        .into_std()
        .saturating_duration_since(*base);
    wall.saturating_add(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

/// 距离 `fire_at` 的下一段等待时长；已到点（含墙钟前跳）返回 `None`。
pub(super) fn next_wait(fire_at: i64, now: i64) -> Option<Duration> {
    let remaining = u64::try_from(fire_at.saturating_sub(now))
        .ok()
        .filter(|ms| *ms > 0)?;
    Some(Duration::from_millis(remaining).min(MAX_TIMER_SEGMENT))
}

/// 按墙钟等待到 `fire_at`：每段至多睡 30 秒，醒来重新核对剩余时间；调用方负责与取消/停机竞争。
pub(super) async fn wait_until(fire_at: i64) {
    while let Some(segment) = next_wait(fire_at, now_ms()) {
        tokio::time::sleep(segment).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_wait_caps_segments_and_detects_due_by_wall_clock() {
        assert_eq!(next_wait(100_000, 0), Some(MAX_TIMER_SEGMENT));
        assert_eq!(next_wait(10_500, 500), Some(Duration::from_secs(10)));
        // 墙钟前跳或恰好到点：无论单调时钟是否走过，立即视为到点。
        assert_eq!(next_wait(1_000, 1_000), None);
        assert_eq!(next_wait(1_000, 90_000), None);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_fires_exactly_at_wall_deadline_across_segments() {
        let fire_at = now_ms() + 70_000;
        let waiter = tokio::spawn(wait_until(fire_at));
        // 逐秒推进：跨越两个 30 秒分段，到点前任何时刻都不得触发。
        for _ in 0..69 {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(!waiter.is_finished(), "未到点不得触发");
        }
        // tokio 定时轮按毫秒向上取整，多给 2ms 余量。
        tokio::time::advance(Duration::from_millis(1_002)).await;
        tokio::task::yield_now().await;
        assert!(waiter.is_finished(), "到点必须触发");
    }
}
