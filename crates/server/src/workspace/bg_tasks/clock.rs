//! 后台定时器时钟源：进程内新建定时器优先使用单调时钟 `Instant`，重启恢复任务回退墙钟 `fire_at`。

use std::time::Duration;

/// 单段最长等待：重启恢复任务按墙钟每段醒来重新判定剩余时间，限制休眠/校时造成的最大偏差。
pub(super) const MAX_TIMER_SEGMENT: Duration = Duration::from_secs(30);

/// 当前墙钟毫秒时间戳。
#[cfg(not(test))]
pub(super) fn now_ms() -> i64 {
    crate::util::now_ms()
}

#[cfg(test)]
std::thread_local! {
    static WALL_SKEW_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// 仅用于当前测试线程模拟系统墙钟回拨或跳变，验证单调定时器不受墙钟抖动影响。
#[cfg(test)]
pub(super) fn set_wall_skew_for_test(skew_ms: i64) {
    WALL_SKEW_MS.with(|cell| cell.set(skew_ms));
}

/// 测试下以首次调用时的墙钟为锚点，叠加 tokio 时钟位移与可选墙钟偏移。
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
    let skew = WALL_SKEW_MS.with(std::cell::Cell::get);
    wall.saturating_add(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .saturating_add(skew)
}

/// 距离 `fire_at` 的下一段等待时长；已到点（含墙钟前跳）返回 `None`。
pub(super) fn next_wait(fire_at: i64, now: i64) -> Option<Duration> {
    let remaining = u64::try_from(fire_at.saturating_sub(now))
        .ok()
        .filter(|ms| *ms > 0)?;
    Some(Duration::from_millis(remaining).min(MAX_TIMER_SEGMENT))
}

/// 按墙钟等待到 `fire_at`：每段至多睡 30 秒，醒来重新核对剩余时间；仅供落盘重启恢复任务使用。
pub(super) async fn wait_until(fire_at: i64) {
    while let Some(segment) = next_wait(fire_at, now_ms()) {
        tokio::time::sleep(segment).await;
    }
}

/// 等待定时器到期：进程内新建任务使用单调截止点 `mono_deadline`，重启恢复任务回退墙钟 `fire_at`。
pub(super) async fn wait_timer(mono_deadline: Option<tokio::time::Instant>, fire_at: Option<i64>) {
    if let Some(deadline) = mono_deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        wait_until(fire_at.unwrap_or(i64::MIN)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_wait_caps_segments_and_detects_due_by_wall_clock() {
        assert_eq!(next_wait(100_000, 0), Some(MAX_TIMER_SEGMENT));
        assert_eq!(next_wait(10_500, 500), Some(Duration::from_secs(10)));
        assert_eq!(next_wait(1_000, 1_000), None);
        assert_eq!(next_wait(1_000, 90_000), None);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_until_fires_exactly_at_wall_deadline_across_segments() {
        set_wall_skew_for_test(0);
        let fire_at = now_ms() + 70_000;
        let waiter = tokio::spawn(wait_timer(None, Some(fire_at)));
        for _ in 0..69 {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(!waiter.is_finished(), "未到点不得触发");
        }
        tokio::time::advance(Duration::from_millis(1_002)).await;
        tokio::task::yield_now().await;
        assert!(waiter.is_finished(), "到点必须触发");
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_timer_ignores_wall_clock_rollback_and_forward_jump() {
        set_wall_skew_for_test(0);
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(10);
        let fire_at = now_ms() + 10_000;

        // 1) 模拟系统时钟向前跳变 +1 小时：单调定时器不得提前抢跑。
        let forward_waiter = tokio::spawn(wait_timer(Some(deadline), Some(fire_at)));
        set_wall_skew_for_test(3_600_000);
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert!(
            !forward_waiter.is_finished(),
            "墙钟前跳不得导致单调定时器抢跑"
        );
        tokio::time::advance(Duration::from_millis(1_002)).await;
        tokio::task::yield_now().await;
        assert!(forward_waiter.is_finished(), "单调截止点到达后必须准时触发");

        // 2) 模拟系统时钟向后回拨 -1 小时：单调定时器不得卡死。
        let next_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let next_fire_at = now_ms() + 5_000;
        let backward_waiter = tokio::spawn(wait_timer(Some(next_deadline), Some(next_fire_at)));
        set_wall_skew_for_test(-3_600_000);
        tokio::time::advance(Duration::from_millis(5_002)).await;
        tokio::task::yield_now().await;
        assert!(
            backward_waiter.is_finished(),
            "墙钟回拨不得导致单调定时器卡死"
        );
        set_wall_skew_for_test(0);
    }
}
