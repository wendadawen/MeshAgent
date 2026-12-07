//! OpenAI Codex 官方额度探测：先检查 `codex login status`，再经 `codex app-server --stdio`
//! 调用官方 JSON-RPC `account/read` 与 `account/rateLimits/read`。

use std::time::Duration;

use mesh_protocol::{QuotaBucket, QuotaSource};
use serde_json::{Value, json};

use crate::codex::find_codex_bin;
use crate::process::run_short;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderQuotaSnapshot;

const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) async fn probe_codex_quota() -> ProviderQuotaSnapshot {
    let Ok(bin) = find_codex_bin() else {
        return ProviderQuotaSnapshot::default();
    };
    let logged_in = match run_short(&bin, &["login", "status"], None, STATUS_TIMEOUT).await {
        Ok(out) => {
            let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
            out.success && !combined.contains("not logged in")
        }
        Err(_) => false,
    };
    if !logged_in {
        return ProviderQuotaSnapshot {
            logged_in: false,
            plan_label: None,
            buckets: Vec::new(),
        };
    }

    let cwd = std::env::temp_dir();
    let args = vec!["app-server".to_string(), "--stdio".to_string()];
    let Ok((ch, rx)) = NdjsonChannel::spawn(&bin, &args, &cwd, &[]) else {
        return ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: None,
            buckets: Vec::new(),
        };
    };
    let (rpc, inbound) = JsonRpcClient::new(ch, rx);
    drop(inbound);
    let init = rpc
        .call(
            "initialize",
            json!({
                "clientInfo": { "name": "meshagent", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": {}
            }),
            Some(RPC_TIMEOUT),
        )
        .await;
    let mut snap = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: None,
        buckets: Vec::new(),
    };
    if init.is_ok() {
        let _ = rpc.notify("initialized", json!({})).await;
        if let Ok(acct) = rpc
            .call(
                "account/read",
                json!({ "refreshToken": false }),
                Some(RPC_TIMEOUT),
            )
            .await
        {
            snap.plan_label = parse_codex_plan(&acct);
        }
        if let Ok(limits) = rpc
            .call("account/rateLimits/read", json!({}), Some(RPC_TIMEOUT))
            .await
        {
            let (plan, buckets) = parse_codex_rate_limits(&limits);
            if snap.plan_label.is_none() {
                snap.plan_label = plan;
            }
            snap.buckets = buckets;
        }
    }
    rpc.shutdown().await;
    snap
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
        let label = win
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .map(format_window_mins)
            .unwrap_or_else(|| fallback_label.to_owned());
        let remaining_percent = win
            .get("usedPercent")
            .and_then(Value::as_f64)
            .map(|used| (100.0 - used).round().clamp(0.0, 100.0) as u8);
        let resets_at = win
            .get("resetsAt")
            .and_then(Value::as_i64)
            .map(normalize_epoch_ms);
        buckets.push(QuotaBucket {
            label,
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
        });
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

fn normalize_epoch_ms(ts: i64) -> i64 {
    if ts > 0 && ts < 10_000_000_000 {
        ts.saturating_mul(1000)
    } else {
        ts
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
        assert_eq!(buckets[0].label, "5 小时");
        assert_eq!(buckets[0].remaining_percent, Some(78));
        assert_eq!(buckets[0].resets_at, Some(1_765_000_000_000));
        assert_eq!(buckets[1].label, "7 天");
        assert_eq!(buckets[1].remaining_percent, Some(36));
    }
}
