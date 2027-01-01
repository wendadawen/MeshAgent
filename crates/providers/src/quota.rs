//! 各厂商官方额度探测共用的百分比换算、时间戳归一与桶构造小工具。

use mesh_protocol::QuotaBucket;
use serde_json::Value;

use crate::traits::ProviderQuotaSnapshot;

/// 官方限额常见时间窗时长（分钟，供各厂商额度解析共用）。
pub(crate) const FIVE_HOUR_MINS: u64 = 5 * 60;
pub(crate) const SEVEN_DAY_MINS: u64 = 7 * 24 * 60;
pub(crate) const THIRTY_DAY_MINS: u64 = 30 * 24 * 60;

/// Claude 未上报重置时间时，只信任五分钟内的额度观测。
pub(crate) const NO_RESET_BUCKET_TTL_MS: i64 = 5 * 60 * 1000;

pub(crate) fn quota_bucket_valid(
    kind: mesh_protocol::ProviderKind,
    bucket: &QuotaBucket,
    checked_at: i64,
    now: i64,
) -> bool {
    match bucket.resets_at {
        Some(ts) => ts > now && ts <= MAX_JS_EPOCH_MS,
        None => {
            kind != mesh_protocol::ProviderKind::Claude
                || now.saturating_sub(checked_at) < NO_RESET_BUCKET_TTL_MS
        }
    }
}

/// 返回当前 Unix 毫秒时间戳。
pub(crate) fn now_epoch_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 构造瞬态失败信号（注册表据此保留上次有效额度并标记 `stale`）。
pub(crate) fn transient_quota_failure() -> ProviderQuotaSnapshot {
    ProviderQuotaSnapshot {
        transient_failure: true,
        ..ProviderQuotaSnapshot::default()
    }
}

/// 构造明确未登录或未安装 CLI 信号（注册表据此清除旧缓存）。
pub(crate) fn logged_out_quota() -> ProviderQuotaSnapshot {
    ProviderQuotaSnapshot {
        confirmed_logged_out: true,
        ..ProviderQuotaSnapshot::default()
    }
}

/// 将已用百分比（0..=100）换算为整数剩余百分比；非有限数返回 `None`，避免把损坏数据误报为 0%。
pub(crate) fn used_to_remaining_opt(used_pct: f64) -> Option<u8> {
    used_pct
        .is_finite()
        .then(|| (100.0 - used_pct).round().clamp(0.0, 100.0) as u8)
}

/// 将剩余比例（0.0..=1.0）换算为整数剩余百分比；非有限数返回 `None`，避免把损坏数据误报为 0%。
pub(crate) fn fraction_to_remaining_opt(remaining_fraction: f64) -> Option<u8> {
    remaining_fraction
        .is_finite()
        .then(|| (remaining_fraction * 100.0).round().clamp(0.0, 100.0) as u8)
}

/// JS `Date` 可安全表示的最大正毫秒时间戳（`±8.64e15`）。
pub(crate) const MAX_JS_EPOCH_MS: i64 = 8_640_000_000_000_000;
/// 区分 Unix 秒与毫秒时间戳的统一阈值（`10^11`：秒侧覆盖至 5138 年，毫秒侧从 1973-03-03 起算，杜绝 `10^10` 边界回跳 316 年）。
const EPOCH_MS_THRESHOLD: i64 = 100_000_000_000;

/// 将 Unix 秒或毫秒时间戳统一归一为毫秒（超 JS `Date` 上限返回 `None`）。
pub(crate) fn normalize_epoch_ms(ts: i64) -> i64 {
    if ts > 0 && ts < EPOCH_MS_THRESHOLD {
        ts.saturating_mul(1000)
    } else {
        ts
    }
}

fn bounded_epoch_ms(ts: i64) -> Option<i64> {
    if ts <= 0 {
        return None;
    }
    let ms = normalize_epoch_ms(ts);
    (1..=MAX_JS_EPOCH_MS).contains(&ms).then_some(ms)
}

fn parse_float_epoch_ms(val: f64) -> Option<i64> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let ms = if val < EPOCH_MS_THRESHOLD as f64 {
        val * 1000.0
    } else {
        val
    };
    if !ms.is_finite() || ms < 1.0 || ms > MAX_JS_EPOCH_MS as f64 {
        return None;
    }
    Some(ms.round() as i64)
}

/// 将 Unix 秒/毫秒数值（含浮点）、数字字符串或 RFC3339 时间字符串统一解析为 JS 安全的正数毫秒时间戳。
pub(crate) fn parse_reset_timestamp(val: Option<&Value>) -> Option<i64> {
    let val = val?;
    if let Some(ts) = val.as_i64() {
        return bounded_epoch_ms(ts);
    }
    if let Some(ts) = val.as_f64() {
        return parse_float_epoch_ms(ts);
    }
    if let Some(raw) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            let ms = dt.timestamp_millis();
            return (1..=MAX_JS_EPOCH_MS).contains(&ms).then_some(ms);
        }
        if let Ok(ts) = raw.parse::<i64>() {
            return bounded_epoch_ms(ts);
        }
        if let Ok(ts) = raw.parse::<f64>() {
            return parse_float_epoch_ms(ts);
        }
    }
    None
}

/// 将展示名称规范化为小写下划线标识符（折叠连续非 ASCII 字母数字，供各厂商额度桶 ID 去重共用）。
pub(crate) fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            // 纯非 ASCII 名称（如中文模型桶名）使用稳定 FNV-1a 短哈希防全部碰撞为同一 ID。
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in trimmed.as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            return format!("u_{:08x}", hash & 0xffff_ffff);
        }
    }
    out
}

/// 构造带稳定结构化元信息的官方实时额度桶。
pub(crate) fn quota_bucket(
    id: impl Into<String>,
    scope: impl Into<String>,
    window_duration_mins: Option<u64>,
    label: impl Into<String>,
    remaining_percent: Option<u8>,
    resets_at: Option<i64>,
    detail: Option<String>,
) -> QuotaBucket {
    QuotaBucket {
        id: Some(id.into()),
        scope: Some(scope.into()),
        window_duration_mins,
        label: label.into(),
        remaining_percent,
        resets_at,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_reset_timestamp_handles_floats_and_rejects_js_overflow() {
        assert_eq!(
            parse_reset_timestamp(Some(&json!(1_798_270_754.0))),
            Some(1_798_270_754_000)
        );
        assert_eq!(
            parse_reset_timestamp(Some(&json!("1798270754.5"))),
            Some(1_798_270_754_500)
        );
        assert_eq!(parse_reset_timestamp(Some(&json!(i64::MAX))), None);
        assert_eq!(
            parse_reset_timestamp(Some(&json!(MAX_JS_EPOCH_MS + 1))),
            None
        );
        assert_eq!(parse_reset_timestamp(Some(&json!(0))), None);
        assert_eq!(parse_reset_timestamp(Some(&json!(-10))), None);
    }

    #[test]
    fn v50_082_096_098_slugify_nan_and_epoch_threshold_guards() {
        // V50-082: 纯非 ASCII 名称产出非空且彼此不碰撞的稳定 slug。
        let a = slugify("混元模型");
        let b = slugify("通义模型");
        assert!(!a.is_empty() && !b.is_empty() && a != b);
        assert_eq!(a, slugify("混元模型"));

        // V50-096: NaN / Infinity 返回 None，避免误报 0% 耗尽。
        assert_eq!(used_to_remaining_opt(f64::NAN), None);
        assert_eq!(fraction_to_remaining_opt(f64::NAN), None);
        assert_eq!(used_to_remaining_opt(f64::INFINITY), None);
        assert_eq!(used_to_remaining_opt(25.0), Some(75));

        // V50-098: 10^10 边界不再跳变 316 年。
        assert_eq!(normalize_epoch_ms(9_999_999_999), 9_999_999_999_000);
        assert_eq!(normalize_epoch_ms(10_000_000_000), 10_000_000_000_000);
    }
}
