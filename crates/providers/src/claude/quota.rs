//! Claude Code 官方登录态与会话流实时限额探测：
//! - 登录态来自官方 `claude auth status --json`（不触碰钥匙串与未公开内部接口）；
//! - 5 小时 / 7 天官方限额窗口来自 Claude Code 对话流中原生上报的 `rate_limits` / `rate_limit_event`。

use std::sync::Mutex;
use std::time::Duration;

use mesh_protocol::{QuotaBucket, QuotaSource};
use serde_json::Value;

use crate::claude::find_claude_bin;
use crate::process::run_short;
use crate::traits::ProviderQuotaSnapshot;

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// 归属于 `ClaudeDriver` 实例的流式限额缓存（零全局静态态，多实例与单测完全隔离）。
#[derive(Default)]
pub(super) struct ClaudeQuotaCache {
    buckets: Mutex<Vec<QuotaBucket>>,
}

impl ClaudeQuotaCache {
    /// 按窗口标签增量合并更新（收到单窗口 `rate_limit_event` 时保留其余窗口，不整表抹除）。
    pub(super) fn record_msg(&self, msg: &Value) {
        let incoming = parse_claude_rate_limits(msg);
        if incoming.is_empty() {
            return;
        }
        let Ok(mut guard) = self.buckets.lock() else {
            return;
        };
        for item in incoming {
            if let Some(existing) = guard.iter_mut().find(|b| b.label == item.label) {
                *existing = item;
            } else {
                guard.push(item);
            }
        }
    }

    /// 读取有效窗口快照：未登录时清空不返回；已超过 `resets_at` 的陈旧窗口自动淘汰。
    pub(super) fn snapshot(&self, logged_in: bool) -> Vec<QuotaBucket> {
        let Ok(mut guard) = self.buckets.lock() else {
            return Vec::new();
        };
        if !logged_in {
            guard.clear();
            return Vec::new();
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        guard.retain(|b| b.resets_at.is_none_or(|ts| ts > now_ms));
        guard.clone()
    }
}

pub(super) async fn probe_claude_quota(cache: &ClaudeQuotaCache) -> ProviderQuotaSnapshot {
    let Ok(bin) = find_claude_bin() else {
        return ProviderQuotaSnapshot::default();
    };
    let auth_probe = run_short(&bin, &["auth", "status", "--json"], None, STATUS_TIMEOUT).await;
    let (logged_in, plan_label, clear_on_logout) = match auth_probe {
        Ok(out) if out.success => {
            let (ok, plan) = parse_auth_status(&out.stdout);
            (ok, plan, !ok)
        }
        // 探测超时或瞬态失败时不清空已缓存的 5h/7d 官方限额窗口。
        _ => (false, None, false),
    };
    let buckets = if clear_on_logout {
        cache.snapshot(false)
    } else if logged_in {
        cache.snapshot(true)
    } else {
        Vec::new()
    };
    ProviderQuotaSnapshot {
        logged_in,
        plan_label,
        buckets,
    }
}

pub(super) fn parse_auth_status(raw: &str) -> (bool, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return (false, None);
    };
    let logged_in = val
        .get("loggedIn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !logged_in {
        return (false, None);
    }
    let plan = val
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(
            || match val.get("authMethod").and_then(Value::as_str).unwrap_or("") {
                "oauth_token" => Some("Claude 订阅".into()),
                "api_key" => Some("API 密钥".into()),
                _ => None,
            },
        );
    (true, plan)
}

pub(super) fn parse_claude_rate_limits(msg: &Value) -> Vec<QuotaBucket> {
    let mut buckets = Vec::new();
    // 形态 1：`{ "rate_limits": { "five_hour": {...}, "seven_day": {...} } }`
    if let Some(rl) = msg.get("rate_limits").filter(|v| v.is_object()) {
        for (key, label) in [("five_hour", "5 小时"), ("seven_day", "7 天")] {
            if let Some(win) = rl.get(key)
                && let Some(bucket) = parse_window(label, win)
            {
                buckets.push(bucket);
            }
        }
    }
    // 形态 2：`{ "type": "rate_limit_event", "rate_limit_info": { "rateLimitType": "five_hour", "utilization": 0.42, "resetsAt": ... } }`
    if buckets.is_empty()
        && let Some(info) = msg.get("rate_limit_info").filter(|v| v.is_object())
    {
        let label = match info
            .get("rateLimitType")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "five_hour" => "5 小时",
            "seven_day" | "seven_day_sonnet" | "seven_day_opus" => "7 天",
            _ => "速率窗口",
        };
        if let Some(bucket) = parse_window(label, info) {
            buckets.push(bucket);
        }
    }
    buckets
}

fn parse_window(label: &str, win: &Value) -> Option<QuotaBucket> {
    let used_pct = if let Some(pct) = win.get("used_percentage").and_then(Value::as_f64) {
        pct
    } else {
        let util = win.get("utilization").and_then(Value::as_f64)?;
        if util <= 1.0 { util * 100.0 } else { util }
    };
    let remaining_percent = Some((100.0 - used_pct).round().clamp(0.0, 100.0) as u8);
    let resets_at = win
        .get("resets_at")
        .or_else(|| win.get("resetsAt"))
        .and_then(Value::as_i64)
        .map(|ts| {
            if ts > 0 && ts < 10_000_000_000 {
                ts.saturating_mul(1000)
            } else {
                ts
            }
        });
    Some(QuotaBucket {
        label: label.to_owned(),
        source: QuotaSource::Official,
        window: None,
        remaining_percent,
        resets_at,
        detail: None,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        has_token_usage: false,
        turns: 0,
        cost_usd_micros: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_auth_status_and_stream_rate_limits() {
        let (logged_in, plan) = parse_auth_status(
            r#"{"loggedIn":true,"authMethod":"oauth_token","configDirectory":"/tmp/.claude"}"#,
        );
        assert!(logged_in);
        assert_eq!(plan.as_deref(), Some("Claude 订阅"));

        let buckets = parse_claude_rate_limits(&json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": 1738425600 },
                "seven_day": { "used_percentage": 41.2, "resets_at": 1738857600 }
            }
        }));
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].label, "5 小时");
        assert_eq!(buckets[0].remaining_percent, Some(77));
        assert_eq!(buckets[0].resets_at, Some(1_738_425_600_000));
        assert_eq!(buckets[1].remaining_percent, Some(59));
    }
}
