//! Claude Code 官方 `get_usage` 控制回包解析（`utilization` 为 0–100 百分比，零钥匙串）。

use mesh_protocol::QuotaBucket;
use serde_json::Value;

use crate::claude::dynamic::unwrap_control_payload;
use crate::json_util::str_field;
use crate::quota::{normalize_epoch_ms, quota_bucket, used_to_remaining};

const FIVE_HOUR_MINS: u64 = 300;
const WEEK_MINS: u64 = 10_080;

fn parse_reset_timestamp(val: Option<&Value>) -> Option<i64> {
    let val = val?;
    if let Some(ts) = val.as_i64() {
        return (ts > 0).then(|| normalize_epoch_ms(ts));
    }
    if let Some(raw) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            return Some(dt.timestamp_millis());
        }
        if let Ok(ts) = raw.parse::<i64>() {
            return (ts > 0).then(|| normalize_epoch_ms(ts));
        }
    }
    None
}

fn slugify(name: &str) -> String {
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
    out
}

fn percent_from_ratio(used: f64, limit: f64) -> Option<f64> {
    if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
        return None;
    }
    let pct = (used / limit) * 100.0;
    pct.is_finite().then(|| pct.clamp(0.0, 100.0))
}

fn parse_spend_bucket(rate_limits: &Value) -> Option<QuotaBucket> {
    let spend_pct = rate_limits.get("spend").and_then(|spend| {
        if spend.get("enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let used = spend.get("used")?;
        let limit = spend.get("limit")?;
        let used_cur = str_field(used, "currency")?.trim();
        let limit_cur = str_field(limit, "currency")?.trim();
        let used_exp = used.get("exponent").and_then(Value::as_u64)?;
        let limit_exp = limit.get("exponent").and_then(Value::as_u64)?;
        if used_cur.is_empty() || used_cur != limit_cur || used_exp != limit_exp {
            return None;
        }
        let used_minor = used.get("amount_minor").and_then(Value::as_f64)?;
        let limit_minor = limit.get("amount_minor").and_then(Value::as_f64)?;
        percent_from_ratio(used_minor, limit_minor)
    });
    let extra = rate_limits.get("extra_usage");
    let extra_enabled = extra
        .and_then(|e| e.get("is_enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let zero_spend_cap = extra_enabled
        && extra
            .and_then(|e| e.get("monthly_limit"))
            .and_then(Value::as_f64)
            .is_some_and(|v| v == 0.0);
    let used_pct = spend_pct.or_else(|| {
        let e = extra.filter(|_| extra_enabled)?;
        let by_ratio = e
            .get("used_credits")
            .and_then(Value::as_f64)
            .zip(e.get("monthly_limit").and_then(Value::as_f64))
            .and_then(|(u, l)| percent_from_ratio(u, l));
        by_ratio.or_else(|| {
            e.get("utilization")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v.clamp(0.0, 100.0))
        })
    });
    if zero_spend_cap && used_pct.is_none() {
        return Some(quota_bucket(
            "monthly_spend",
            "global",
            None,
            "月度额外消费",
            Some(0),
            None,
            Some("已达零消费上限".into()),
        ));
    }
    used_pct.map(|pct| {
        quota_bucket(
            "monthly_spend",
            "global",
            None,
            "月度额外消费",
            Some(used_to_remaining(pct)),
            None,
            zero_spend_cap.then(|| "已达零消费上限".into()),
        )
    })
}

/// 解析官方 `get_usage` 控制回包（`utilization` 为 0–100 百分比，不同于流式事件的 0–1）。
/// 返回 `(buckets, overage_included_display_name)`。
pub(super) fn parse_get_usage_response(resp: &Value) -> (Vec<QuotaBucket>, Option<String>) {
    let payload = unwrap_control_payload(resp);
    if payload
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return (Vec::new(), None);
    }
    let Some(rl) = payload.get("rate_limits").filter(|v| v.is_object()) else {
        return (Vec::new(), None);
    };
    let mut buckets = Vec::new();
    let fixed: &[(&str, &str, u64, &str)] = &[
        ("five_hour", "global", FIVE_HOUR_MINS, "5 小时"),
        ("seven_day", "global", WEEK_MINS, "7 天"),
        ("seven_day_sonnet", "sonnet", WEEK_MINS, "7 天 (Sonnet)"),
        ("seven_day_opus", "opus", WEEK_MINS, "7 天 (Opus)"),
    ];
    for &(id, scope, mins, label) in fixed {
        let Some(win) = rl.get(id).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(util) = win
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        let resets_at = parse_reset_timestamp(win.get("resets_at").or_else(|| win.get("resetsAt")));
        buckets.push(quota_bucket(
            id,
            scope,
            Some(mins),
            label,
            Some(used_to_remaining(util)),
            resets_at,
            None,
        ));
    }
    let mut overage_name = None;
    if let Some(scoped) = rl.get("model_scoped").and_then(Value::as_array) {
        for entry in scoped {
            let Some(name) = str_field(entry, "display_name")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(util) = entry
                .get("utilization")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
            else {
                continue;
            };
            let slug = slugify(name);
            let id = if slug.is_empty() {
                "seven_day_scoped".to_owned()
            } else {
                format!("seven_day_{slug}")
            };
            let scope = if slug.is_empty() { "scoped" } else { &slug };
            let resets_at =
                parse_reset_timestamp(entry.get("resets_at").or_else(|| entry.get("resetsAt")));
            buckets.push(quota_bucket(
                id,
                scope,
                Some(WEEK_MINS),
                name,
                Some(used_to_remaining(util)),
                resets_at,
                None,
            ));
            if overage_name.is_none() {
                overage_name = Some(name.to_owned());
            }
        }
    }
    if let Some(spend) = parse_spend_bucket(rl) {
        buckets.push(spend);
    }
    (buckets, overage_name)
}
