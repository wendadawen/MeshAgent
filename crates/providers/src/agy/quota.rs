//! Antigravity (`agy`) 官方额度探测：完全基于 `agy usage --json` 原生结构化输出。

use std::time::Duration;

use chrono::DateTime;
use serde_json::Value;

use crate::agy::find_agy_bin;
use crate::process::run_short;
use crate::quota::{
    fraction_to_remaining, logged_out_quota, now_epoch_ms, quota_bucket, transient_quota_failure,
};
use crate::traits::ProviderQuotaSnapshot;

const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn probe_agy_quota() -> ProviderQuotaSnapshot {
    let Some(bin) = find_agy_bin() else {
        return logged_out_quota();
    };
    let Ok(out) = run_short(&bin, &["usage", "--json"], QUOTA_TIMEOUT).await else {
        return transient_quota_failure();
    };
    if !out.success {
        let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
        if combined.contains("not logged in") || combined.contains("unauthenticated") {
            return logged_out_quota();
        }
        return transient_quota_failure();
    }
    parse_agy_usage_json(&out.stdout).unwrap_or_else(transient_quota_failure)
}

pub(super) fn parse_agy_usage_json(raw: &str) -> Option<ProviderQuotaSnapshot> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    if status.eq_ignore_ascii_case("UNAUTHENTICATED") {
        return Some(logged_out_quota());
    }
    if !status.eq_ignore_ascii_case("SUCCESS") {
        return None;
    }
    let groups = val
        .pointer("/command/data/groups")
        .and_then(Value::as_array)?;
    let mut buckets = Vec::new();
    for group in groups {
        let raw_group = group.get("name").and_then(Value::as_str).unwrap_or("");
        let (scope, group_name) = normalize_group(raw_group);
        let Some(items) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let (window_key, window_mins, window_label) = normalize_window(
                item.get("window").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
            );
            let bucket_id = if scope == "global" {
                window_key.to_owned()
            } else {
                format!("{scope}_{window_key}")
            };
            let label = if group_name.is_empty() {
                window_label.to_owned()
            } else {
                format!("{group_name} · {window_label}")
            };
            let disabled = item
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let remaining_percent = if disabled {
                None
            } else {
                item.get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .map(fraction_to_remaining)
            };
            let resets_at = item
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis());
            let detail = disabled.then(|| "受周额度限制，暂不适用".to_owned());
            buckets.push(quota_bucket(
                bucket_id,
                scope.clone(),
                window_mins,
                label,
                remaining_percent,
                resets_at,
                detail,
            ));
        }
    }
    Some(ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("Antigravity".into()),
        buckets,
        checked_at: Some(now_epoch_ms()),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    })
}

fn normalize_group(raw: &str) -> (String, String) {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("gemini") {
        ("gemini".into(), "Gemini".into())
    } else if lower.contains("claude") || lower.contains("gpt") {
        ("claude_gpt".into(), "Claude / GPT".into())
    } else {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            ("global".into(), String::new())
        } else {
            let slug: String = trimmed
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            (slug.trim_matches('_').to_owned(), trimmed.to_owned())
        }
    }
}

fn normalize_window(
    window: Option<&str>,
    name: Option<&str>,
) -> (&'static str, Option<u64>, &'static str) {
    match window.unwrap_or("").to_ascii_lowercase().as_str() {
        "5h" => ("5h", Some(300), "5 小时"),
        "weekly" | "7d" => ("7d", Some(10_080), "7 天"),
        _ => {
            let n = name.unwrap_or("").to_ascii_lowercase();
            if n.contains("five") || n.contains("5") {
                ("5h", Some(300), "5 小时")
            } else if n.contains("week") {
                ("7d", Some(10_080), "7 天")
            } else {
                ("window", None, "窗口")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_usage_json_and_handles_disabled_bucket() {
        let sample = r#"{
          "status": "SUCCESS",
          "command": {
            "name": "usage",
            "data": {
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    { "window": "weekly", "remaining_fraction": 0.7327, "reset_time": "2026-12-13T03:34:41Z" },
                    { "window": "5h", "remaining_fraction": 0.8449, "reset_time": "2026-12-07T06:47:12Z" }
                  ]
                },
                {
                  "name": "Claude and GPT models",
                  "buckets": [
                    { "window": "weekly", "remaining_fraction": 0, "reset_time": "2026-12-09T22:50:25Z" },
                    { "window": "5h", "disabled": true, "remaining_fraction": 1 }
                  ]
                }
              ]
            }
          }
        }"#;
        let snap = parse_agy_usage_json(sample).expect("parse agy usage");
        assert!(snap.logged_in);
        assert_eq!(snap.buckets.len(), 4);
        assert_eq!(snap.buckets[0].id.as_deref(), Some("gemini_7d"));
        assert_eq!(snap.buckets[0].scope.as_deref(), Some("gemini"));
        assert_eq!(snap.buckets[0].window_duration_mins, Some(10_080));
        assert_eq!(snap.buckets[0].label, "Gemini · 7 天");
        assert_eq!(snap.buckets[0].remaining_percent, Some(73));
        assert!(snap.buckets[0].resets_at.is_some());
        assert_eq!(snap.buckets[1].id.as_deref(), Some("gemini_5h"));
        assert_eq!(snap.buckets[1].window_duration_mins, Some(300));
        assert_eq!(snap.buckets[1].label, "Gemini · 5 小时");
        assert_eq!(snap.buckets[1].remaining_percent, Some(84));
        assert_eq!(snap.buckets[2].id.as_deref(), Some("claude_gpt_7d"));
        assert_eq!(snap.buckets[2].scope.as_deref(), Some("claude_gpt"));
        assert_eq!(snap.buckets[2].label, "Claude / GPT · 7 天");
        assert_eq!(snap.buckets[2].remaining_percent, Some(0));
        assert_eq!(snap.buckets[3].id.as_deref(), Some("claude_gpt_5h"));
        assert_eq!(snap.buckets[3].remaining_percent, None);
        assert!(snap.buckets[3].detail.is_some());
    }
}
