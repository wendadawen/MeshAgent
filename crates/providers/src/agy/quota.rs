//! Antigravity (`agy`) 官方额度探测：完全基于 `agy usage --json` 原生结构化输出。

use std::time::Duration;

use chrono::DateTime;
use mesh_protocol::{QuotaBucket, QuotaSource};
use serde_json::Value;

use crate::process::{find_binary, run_short};
use crate::traits::ProviderQuotaSnapshot;

const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["agy"];

pub(super) async fn probe_agy_quota() -> ProviderQuotaSnapshot {
    let Some(bin) = find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES) else {
        return ProviderQuotaSnapshot::default();
    };
    let Ok(out) = run_short(&bin, &["usage", "--json"], None, &[], QUOTA_TIMEOUT).await else {
        return ProviderQuotaSnapshot::default();
    };
    if !out.success {
        return ProviderQuotaSnapshot::default();
    }
    parse_agy_usage_json(&out.stdout).unwrap_or_default()
}

pub(super) fn parse_agy_usage_json(raw: &str) -> Option<ProviderQuotaSnapshot> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    if !status.eq_ignore_ascii_case("SUCCESS") {
        return None;
    }
    let groups = val
        .pointer("/command/data/groups")
        .and_then(Value::as_array)?;
    let mut buckets = Vec::new();
    for group in groups {
        let group_name = short_group_name(group.get("name").and_then(Value::as_str).unwrap_or(""));
        let Some(items) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let window = short_window_name(
                item.get("window").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
            );
            let label = if group_name.is_empty() {
                window.to_owned()
            } else {
                format!("{group_name} · {window}")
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
                    .map(|f| (f * 100.0).round().clamp(0.0, 100.0) as u8)
            };
            let resets_at = item
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis());
            let detail = disabled.then(|| "受周额度限制，暂不适用".to_owned());
            buckets.push(QuotaBucket {
                label,
                source: QuotaSource::Official,
                window: None,
                remaining_percent,
                resets_at,
                detail,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                has_token_usage: false,
                turns: 0,
                cost_usd_micros: 0,
            });
        }
    }
    Some(ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: Some("Antigravity".into()),
        buckets,
    })
}

fn short_group_name(raw: &str) -> &str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("gemini") {
        "Gemini"
    } else if lower.contains("claude") || lower.contains("gpt") {
        "Claude / GPT"
    } else {
        raw.trim()
    }
}

fn short_window_name(window: Option<&str>, name: Option<&str>) -> &'static str {
    match window.unwrap_or("").to_ascii_lowercase().as_str() {
        "5h" => "5 小时",
        "weekly" | "7d" => "7 天",
        _ => {
            let n = name.unwrap_or("").to_ascii_lowercase();
            if n.contains("five") || n.contains("5") {
                "5 小时"
            } else if n.contains("week") {
                "7 天"
            } else {
                "窗口"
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
        assert_eq!(snap.buckets[0].label, "Gemini · 7 天");
        assert_eq!(snap.buckets[0].remaining_percent, Some(73));
        assert!(snap.buckets[0].resets_at.is_some());
        assert_eq!(snap.buckets[1].label, "Gemini · 5 小时");
        assert_eq!(snap.buckets[1].remaining_percent, Some(84));
        assert_eq!(snap.buckets[2].label, "Claude / GPT · 7 天");
        assert_eq!(snap.buckets[2].remaining_percent, Some(0));
        assert_eq!(snap.buckets[3].remaining_percent, None);
        assert!(snap.buckets[3].detail.is_some());
    }
}
