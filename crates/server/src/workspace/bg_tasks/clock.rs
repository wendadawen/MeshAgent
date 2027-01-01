//! 后台定时器时钟源：进程内定时器优先使用含休眠时间的单调时钟（由 `mesh_execution::monotonic_boottime_ms`
//! 直接经 `clock_gettime` 零 `unsafe` / 零进程开销读取），不受墙钟跳变影响且系统休眠醒来按期触发；重启恢复任务回退墙钟 `fire_at`。

use std::time::Duration;

/// 单段最长等待：按段醒来重新核对含休眠单调时钟或墙钟剩余时间，避免休眠后计时冻结。
pub(super) const MAX_TIMER_SEGMENT: Duration = Duration::from_secs(30);

/// 当前墙钟毫秒时间戳。
#[cfg(not(test))]
pub(super) fn now_ms() -> i64 {
    crate::util::now_ms()
}

#[cfg(test)]
std::thread_local! {
    static WALL_SKEW_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    static BOOT_SLEEP_SKEW_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// 仅用于当前测试线程模拟系统墙钟回拨或跳变，验证单调定时器不受墙钟抖动影响。
#[cfg(test)]
pub(super) fn set_wall_skew_for_test(skew_ms: i64) {
    WALL_SKEW_MS.with(|cell| cell.set(skew_ms));
}

/// 仅用于当前测试线程模拟系统休眠期间 `Instant` 冻结而含休眠单调时钟前进。
#[cfg(test)]
pub(super) fn set_boot_sleep_skew_for_test(skew_ms: i64) {
    BOOT_SLEEP_SKEW_MS.with(|cell| cell.set(skew_ms));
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

/// 读取当前含系统休眠时间的单调时钟（毫秒）。
pub(super) fn boot_now_ms() -> Option<u64> {
    #[cfg(test)]
    {
        use std::sync::OnceLock;
        static BOOT_ANCHOR: OnceLock<std::time::Instant> = OnceLock::new();
        let base = BOOT_ANCHOR.get_or_init(std::time::Instant::now);
        let elapsed = tokio::time::Instant::now()
            .into_std()
            .saturating_duration_since(*base);
        let raw = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
        let sleep_skew = BOOT_SLEEP_SKEW_MS.with(std::cell::Cell::get);
        u64::try_from(raw.saturating_add(sleep_skew).max(0)).ok()
    }
    #[cfg(not(test))]
    {
        mesh_execution::monotonic_boottime_ms()
    }
}

/// 计算从此刻起经过 `delay` 后的含休眠单调截止点（毫秒）。
pub(super) fn boot_deadline_for(delay: Duration) -> Option<u64> {
    let now = boot_now_ms()?;
    let add_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    Some(now.saturating_add(add_ms))
}

/// 距离 `fire_at` 的下一段等待时长；已到点（含墙钟前跳）返回 `None`。
pub(super) fn next_wait(fire_at: i64, now: i64) -> Option<Duration> {
    let remaining = u64::try_from(fire_at.saturating_sub(now))
        .ok()
        .filter(|ms| *ms > 0)?;
    Some(Duration::from_millis(remaining).min(MAX_TIMER_SEGMENT))
}

fn next_wait_boot(deadline_ms: u64, now_ms: u64) -> Option<Duration> {
    let remaining = deadline_ms.checked_sub(now_ms).filter(|ms| *ms > 0)?;
    Some(Duration::from_millis(remaining).min(MAX_TIMER_SEGMENT))
}

/// 按墙钟等待到 `fire_at`：每段至多睡 30 秒，醒来重新核对剩余时间；仅供落盘重启恢复任务使用。
pub(super) async fn wait_until(fire_at: i64) {
    while let Some(segment) = next_wait(fire_at, now_ms()) {
        tokio::time::sleep(segment).await;
    }
}

/// 等待定时器到期：进程内新建任务优先使用含休眠单调截止点 `boot_deadline`，
/// 不可用时回退 `mono_deadline`，落盘重启恢复任务回退墙钟 `fire_at`。
pub(super) async fn wait_timer(
    boot_deadline: Option<u64>,
    mono_deadline: Option<tokio::time::Instant>,
    fire_at: Option<i64>,
) {
    if let Some(target_ms) = boot_deadline {
        while let Some(now_boot) = boot_now_ms() {
            let Some(segment) = next_wait_boot(target_ms, now_boot) else {
                return;
            };
            tokio::time::sleep(segment).await;
        }
    }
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
        set_boot_sleep_skew_for_test(0);
        let fire_at = now_ms() + 70_000;
        let waiter = tokio::spawn(wait_timer(None, None, Some(fire_at)));
        for _ in 0..69 {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(!waiter.is_finished(), "未到点不得触发");
        }
        tokio::time::advance(Duration::from_millis(1_002)).await;
        tokio::task::yield_now().await;
        assert!(waiter.is_finished(), "到点必须触发");
    }

    #[tokio::test(start_paused = true)]
    async fn boot_timer_ignores_wall_jumps_and_advances_across_system_sleep() {
        set_wall_skew_for_test(0);
        set_boot_sleep_skew_for_test(0);
        let start = tokio::time::Instant::now();
        let boot_dl = boot_deadline_for(Duration::from_secs(120));
        let mono_dl = start + Duration::from_secs(120);
        let fire_at = now_ms() + 120_000;

        // 1) 模拟系统墙钟前跳 +1 小时：含休眠单调定时器不得提前抢跑。
        let waiter = tokio::spawn(wait_timer(boot_dl, Some(mono_dl), Some(fire_at)));
        set_wall_skew_for_test(3_600_000);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "墙钟前跳不得抢跑");

        // 2) 模拟系统休眠 100 秒（Instant 冻结仅推进 30s 段尾，而含休眠单调时钟推进 +100s）-> 醒来按期触发。
        set_boot_sleep_skew_for_test(100_000);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert!(
            waiter.is_finished(),
            "休眠醒来后含休眠单调时钟已到点，必须按期触发"
        );

        // 3) 模拟系统墙钟回拨 -1 小时：定时器不得卡死。
        set_boot_sleep_skew_for_test(0);
        let back_dl = boot_deadline_for(Duration::from_secs(5));
        let back_mono = tokio::time::Instant::now() + Duration::from_secs(5);
        let back_waiter =
            tokio::spawn(wait_timer(back_dl, Some(back_mono), Some(now_ms() + 5_000)));
        set_wall_skew_for_test(-3_600_000);
        tokio::time::advance(Duration::from_millis(5_002)).await;
        tokio::task::yield_now().await;
        assert!(back_waiter.is_finished(), "墙钟回拨不得卡死");
        set_wall_skew_for_test(0);
        set_boot_sleep_skew_for_test(0);
    }
}
