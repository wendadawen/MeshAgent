//! 后台定时器时钟源：进程内定时器优先使用含休眠时间的单调时钟（Linux `/proc/uptime`=`CLOCK_BOOTTIME`，
//! macOS `kern.boottime` 差值），不受墙钟跳变影响且系统休眠醒来按期触发；重启恢复任务回退墙钟 `fire_at`。
//!
//! 根工作区 `Cargo.toml` 启用 `unsafe_code = "forbid"`，故严禁 FFI，全部采用零 `unsafe` 系统接口。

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

/// 解析 Linux `/proc/uptime` 首字段（单位秒，内核基于 `CLOCK_BOOTTIME` 含休眠时间）为毫秒。
#[cfg(any(test, target_os = "linux"))]
fn parse_proc_uptime_ms(raw: &str) -> Option<u64> {
    let first = raw.split_whitespace().next()?;
    let (sec_str, frac_str) = first.split_once('.').unwrap_or((first, ""));
    let secs = sec_str.parse::<u64>().ok()?;
    let mut millis = 0u64;
    let mut weight = 100u64;
    for b in frac_str.bytes().take(3) {
        if !b.is_ascii_digit() {
            return None;
        }
        millis += u64::from(b - b'0') * weight;
        weight /= 10;
    }
    secs.checked_mul(1000)?.checked_add(millis)
}

/// 解析 macOS `/usr/sbin/sysctl -n kern.boottime` 输出（`{ sec = ..., usec = ... }`）为开机墙钟毫秒数。
#[cfg(any(test, target_os = "macos"))]
fn parse_darwin_boottime_ms(raw: &str) -> Option<i64> {
    let parse_field = |key: &str| -> Option<i64> {
        let after = raw.split_once(key)?.1;
        let digits: String = after
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        digits.parse::<i64>().ok()
    };
    let sec = parse_field("sec =")?;
    let usec = parse_field("usec =").unwrap_or(0);
    sec.checked_mul(1000)?.checked_add(usec / 1000)
}

/// 读取当前含系统休眠时间的单调时钟（毫秒）。
#[cfg(any(test, target_os = "macos"))]
const MACOS_SYSCTL_MAX_ATTEMPTS: usize = 3;

#[cfg(any(test, target_os = "macos"))]
async fn retry_boot_now<F, Fut>(max_attempts: usize, mut probe: F) -> Option<u64>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<u64>>,
{
    for _ in 0..max_attempts {
        if let Some(ms) = probe().await {
            return Some(ms);
        }
    }
    None
}

#[cfg(all(not(test), target_os = "macos"))]
async fn probe_darwin_boot_now_ms() -> Option<u64> {
    let mut cmd = tokio::process::Command::new("/usr/sbin/sysctl");
    cmd.arg("-n").arg("kern.boottime").kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(1), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let boot_wall_ms = parse_darwin_boottime_ms(text)?;
    u64::try_from(crate::util::now_ms().checked_sub(boot_wall_ms)?).ok()
}

pub(super) async fn boot_now_ms() -> Option<u64> {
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
    #[cfg(all(not(test), target_os = "linux"))]
    {
        let raw = tokio::fs::read_to_string("/proc/uptime").await.ok()?;
        parse_proc_uptime_ms(&raw)
    }
    #[cfg(all(not(test), target_os = "macos"))]
    {
        retry_boot_now(MACOS_SYSCTL_MAX_ATTEMPTS, probe_darwin_boot_now_ms).await
    }
    #[cfg(all(not(test), not(any(target_os = "linux", target_os = "macos"))))]
    {
        None
    }
}

/// 计算从此刻起经过 `delay` 后的含休眠单调截止点（毫秒）。
pub(super) async fn boot_deadline_for(delay: Duration) -> Option<u64> {
    let now = boot_now_ms().await?;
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
        while let Some(now_boot) = boot_now_ms().await {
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
    fn parses_linux_proc_uptime_and_darwin_boottime() {
        assert_eq!(
            parse_proc_uptime_ms("12345.67 98765.43\n"),
            Some(12_345_670)
        );
        assert_eq!(parse_proc_uptime_ms("42 10\n"), Some(42_000));
        assert_eq!(parse_proc_uptime_ms("bad"), None);
        assert_eq!(
            parse_darwin_boottime_ms(
                "{ sec = 1797476533, usec = 604725 } Thu Dec 17 11:02:13 2026"
            ),
            Some(1_797_476_533_604)
        );
        assert_eq!(parse_darwin_boottime_ms("invalid"), None);
    }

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
        let boot_dl = boot_deadline_for(Duration::from_secs(120)).await;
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
        let back_dl = boot_deadline_for(Duration::from_secs(5)).await;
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

    #[tokio::test]
    async fn retry_boot_now_retries_transient_none_up_to_cap() {
        let mut attempts = 0usize;
        let ok = retry_boot_now(MACOS_SYSCTL_MAX_ATTEMPTS, || {
            attempts += 1;
            let n = attempts;
            async move { (n == 3).then_some(42_000) }
        })
        .await;
        assert_eq!(ok, Some(42_000));
        assert_eq!(attempts, 3);

        let mut fail_attempts = 0usize;
        let none = retry_boot_now(MACOS_SYSCTL_MAX_ATTEMPTS, || {
            fail_attempts += 1;
            async { None }
        })
        .await;
        assert_eq!(none, None);
        assert_eq!(fail_attempts, MACOS_SYSCTL_MAX_ATTEMPTS);
    }
}
