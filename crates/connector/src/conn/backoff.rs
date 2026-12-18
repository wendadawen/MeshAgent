//! 重连指数退避与 ±25% 随机抖动（Jitter）计算。
//!
//! 防止长时间断网或中继重启恢复瞬间多端同步齐刷刷重拨造成惊群效应与移动端后台空耗电。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 抖动下限（千分比）：`0.75 * base`。
const JITTER_MIN_PERMILLE: u64 = 750;
/// 抖动区间宽度（千分比）：覆盖 `750..=1250`，即 `±25%`。
const JITTER_SPAN_PERMILLE: u64 = 501;
/// 递增序号确保同一纳秒内的连续采样依然分散。
static SAMPLE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成伪随机 `u64` 样本（复用标准库 OS 随机种子 `RandomState`，零新增依赖）。
pub(super) fn random_sample() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    let seq = SAMPLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    hasher.finish()
}

/// 指数翻倍基准退避时长，封顶 `max`。
pub(super) fn grow_backoff(current: Duration, max: Duration) -> Duration {
    match current.checked_mul(2) {
        Some(next) => next.min(max),
        None => max,
    }
}

/// 对基准退避时长施加 `±25%` 随机抖动，结果严格限制在 `[0, max]` 内。
///
/// 使用整数千分比运算规避浮点舍入误差与溢出。
pub(super) fn jitter_backoff(base: Duration, max: Duration, sample: u64) -> Duration {
    if base.is_zero() || max.is_zero() {
        return Duration::ZERO;
    }
    let clamped = base.min(max);
    let factor = JITTER_MIN_PERMILLE + (sample % JITTER_SPAN_PERMILLE);
    let jittered_nanos = clamped.as_nanos().saturating_mul(u128::from(factor)) / 1000;
    let max_nanos = max.as_nanos();
    let final_nanos = jittered_nanos.min(max_nanos);
    let secs = u64::try_from(final_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let subsec = u32::try_from(final_nanos % 1_000_000_000).unwrap_or(0);
    Duration::new(secs, subsec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grow_backoff_doubles_and_caps_at_30s() {
        let max = Duration::from_secs(30);
        let mut cur = Duration::from_millis(200);
        let expected = [
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_millis(6_400),
            Duration::from_millis(12_800),
            Duration::from_millis(25_600),
            Duration::from_secs(30),
            Duration::from_secs(30),
        ];
        for exp in expected {
            cur = grow_backoff(cur, max);
            assert_eq!(cur, exp);
        }
    }

    #[test]
    fn jitter_stays_within_plus_minus_25_percent_and_respects_cap() {
        let max = Duration::from_secs(30);
        let base = Duration::from_secs(4);
        assert_eq!(jitter_backoff(base, max, 0), Duration::from_secs(3));
        assert_eq!(jitter_backoff(base, max, 250), Duration::from_secs(4));
        assert_eq!(jitter_backoff(base, max, 500), Duration::from_secs(5));
        for sample in 0..1000 {
            let d = jitter_backoff(base, max, sample);
            assert!(d >= Duration::from_secs(3), "sample={sample} got {d:?}");
            assert!(d <= Duration::from_secs(5), "sample={sample} got {d:?}");
        }
        // 基准已达上限时，抖动下限为 22.5s，上限严格封顶 30s。
        assert_eq!(jitter_backoff(max, max, 0), Duration::from_millis(22_500));
        assert_eq!(jitter_backoff(max, max, 500), max);
    }

    #[test]
    fn random_samples_produce_varied_jitter_values() {
        let base = Duration::from_secs(10);
        let max = Duration::from_secs(30);
        let mut min_d = Duration::MAX;
        let mut max_d = Duration::ZERO;
        for _ in 0..64 {
            let d = jitter_backoff(base, max, random_sample());
            assert!(d >= Duration::from_millis(7_500));
            assert!(d <= Duration::from_millis(12_500));
            min_d = min_d.min(d);
            max_d = max_d.max(d);
        }
        assert!(max_d > min_d, "连续采样应产生分散抖动区间");
    }

    #[test]
    fn zero_base_or_zero_max_returns_zero() {
        assert_eq!(
            jitter_backoff(Duration::ZERO, Duration::from_secs(30), 123),
            Duration::ZERO
        );
        assert_eq!(
            jitter_backoff(Duration::from_secs(5), Duration::ZERO, 123),
            Duration::ZERO
        );
    }
}
