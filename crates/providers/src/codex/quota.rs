//! OpenAI Codex 官方额度探测：先检查 `codex login status`，再经 `codex app-server --stdio`
//! 调用官方 JSON-RPC `account/read` 与 `account/rateLimits/read`。

use std::time::Duration;

use mesh_protocol::QuotaBucket;
use serde_json::{Value, json};

use crate::codex::{find_codex_bin, with_probe_rpc};
use crate::process::run_short;
use crate::quota::{
    logged_out_quota, normalize_epoch_ms, now_epoch_ms, quota_bucket, transient_quota_failure,
    used_to_remaining,
};
use crate::traits::ProviderQuotaSnapshot;

const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) async fn probe_codex_quota() -> ProviderQuotaSnapshot {
    let Ok(bin) = find_codex_bin() else {
        return logged_out_quota();
    };
    match run_short(&bin, &["login", "status"], STATUS_TIMEOUT).await {
        Ok(out) => {
            let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
            if combined.contains("not logged in") {
                return logged_out_quota();
            }
            if !out.success {
                return transient_quota_failure();
            }
        }
        Err(_) => return transient_quota_failure(),
    }

    with_probe_rpc(&bin, PROBE_TIMEOUT, async |rpc| {
        let mut snap = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: None,
            buckets: Vec::new(),
            checked_at: Some(now_epoch_ms()),
            stale: None,
            transient_failure: false,
            confirmed_logged_out: false,
        };
        let (acct, limits) = tokio::join!(
            rpc.call(
                "account/read",
                json!({ "refreshToken": false }),
                Some(RPC_TIMEOUT),
            ),
            rpc.call("account/rateLimits/read", json!({}), Some(RPC_TIMEOUT)),
        );
        let acct_ok = acct.is_ok();
        let limits_ok = limits.is_ok();
        if let Ok(acct) = acct {
            snap.plan_label = parse_codex_plan(&acct);
        }
        if let Ok(limits) = limits {
            let (plan, buckets) = parse_codex_rate_limits(&limits);
            if snap.plan_label.is_none() {
                snap.plan_label = plan;
            }
            snap.buckets = buckets;
        }
        if !acct_ok && !limits_ok {
            return ProviderQuotaSnapshot {
                logged_in: true,
                transient_failure: true,
                checked_at: None,
                ..snap
            };
        }
        snap
    })
    .await
    .unwrap_or(ProviderQuotaSnapshot {
        logged_in: true,
        transient_failure: true,
        ..ProviderQuotaSnapshot::default()
    })
}

pub(super) fn parse_codex_plan(acct: &Value) -> Option<String> {
    let raw = acct
        .pointer("/account/planType")
        .or_else(|| acct.get("planType"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    Some(format_plan_name(raw))
}

pub(super) fn parse_codex_rate_limits(res: &Value) -> (Option<String>, Vec<QuotaBucket>) {
    let root = res.get("rateLimits").unwrap_or(res);
    let plan = root
        .get("planType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(format_plan_name);
    let mut buckets = Vec::new();
    for (field, fallback_label) in [("primary", "5 小时"), ("secondary", "7 天")] {
        let Some(win) = root.get(field).filter(|v| v.is_object()) else {
            continue;
        };
        let window_mins = win.get("windowDurationMins").and_then(Value::as_u64);
        let id = match window_mins {
            Some(300) => "five_hour".to_owned(),
            Some(10_080) => "seven_day".to_owned(),
            Some(mins) => format!("window_{mins}m"),
            None => field.to_owned(),
        };
        let label = window_mins
            .map(format_window_mins)
            .unwrap_or_else(|| fallback_label.to_owned());
        let remaining_percent = win
            .get("usedPercent")
            .and_then(Value::as_f64)
            .map(used_to_remaining);
        let resets_at = win
            .get("resetsAt")
            .and_then(Value::as_i64)
            .map(normalize_epoch_ms);
        buckets.push(quota_bucket(
            id,
            "global",
            window_mins,
            label,
            remaining_percent,
            resets_at,
            None,
        ));
    }
    (plan, buckets)
}

fn format_plan_name(raw: &str) -> String {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn format_window_mins(mins: u64) -> String {
    if mins == 300 {
        "5 小时".into()
    } else if mins == 10_080 {
        "7 天".into()
    } else if mins >= 1_440 && mins.is_multiple_of(1_440) {
        format!("{} 天", mins / 1_440)
    } else if mins >= 60 && mins.is_multiple_of(60) {
        format!("{} 小时", mins / 60)
    } else {
        format!("{mins} 分钟")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_rate_limits_windows() {
        let sample = json!({
            "rateLimits": {
                "planType": "plus",
                "primary": { "usedPercent": 22.4, "windowDurationMins": 300, "resetsAt": 1765000000 },
                "secondary": { "usedPercent": 64.0, "windowDurationMins": 10080, "resetsAt": 1765500000 }
            }
        });
        let (plan, buckets) = parse_codex_rate_limits(&sample);
        assert_eq!(plan.as_deref(), Some("Plus"));
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].id.as_deref(), Some("five_hour"));
        assert_eq!(buckets[0].scope.as_deref(), Some("global"));
        assert_eq!(buckets[0].window_duration_mins, Some(300));
        assert_eq!(buckets[0].label, "5 小时");
        assert_eq!(buckets[0].remaining_percent, Some(78));
        assert_eq!(buckets[0].resets_at, Some(1_765_000_000_000));
        assert_eq!(buckets[1].id.as_deref(), Some("seven_day"));
        assert_eq!(buckets[1].window_duration_mins, Some(10_080));
        assert_eq!(buckets[1].label, "7 天");
        assert_eq!(buckets[1].remaining_percent, Some(36));
    }
}
