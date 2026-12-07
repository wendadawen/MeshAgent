//! Cursor 额度探测隔离模块（单文件可替换）：
//! 1. 先经官方 `agent about --format json` 获取登录态与套餐类型（如 `Team` / `Pro`）；
//! 2. 再按只读方式读取本机 Cursor IDE `state.vscdb` 中的登录令牌并查询 `GetCurrentPeriodUsage`；
//! 3. 严格 fail-soft：若本机未装 Cursor IDE、未登录或上游接口变动，自动降级为套餐 + 本地统计，绝不报错。
//!    未来 Cursor CLI 新增官方 `usage` 命令或上游接口调整时，仅需修改本文件。

use std::path::PathBuf;
use std::process::Stdio;
use std::str::FromStr;
use std::time::Duration;

use mesh_protocol::{QuotaBucket, QuotaSource};
use serde_json::Value;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::process::{find_binary, run_short};
use crate::traits::ProviderQuotaSnapshot;

const CLI_TIMEOUT: Duration = Duration::from_secs(8);
const HTTP_TIMEOUT_SECS: u64 = 5;
const CANDIDATES: &[&str] = &["agent", "cursor-agent"];
const USAGE_ENDPOINT: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";

pub(super) async fn probe_cursor_quota() -> ProviderQuotaSnapshot {
    let (logged_in, plan_label) = probe_agent_about().await;
    let buckets = match read_cursor_ide_token().await {
        Some(token) => fetch_cursor_period_usage(&token)
            .await
            .map(|body| parse_cursor_period_usage(&body))
            .unwrap_or_default(),
        None => Vec::new(),
    };
    ProviderQuotaSnapshot {
        logged_in: logged_in || !buckets.is_empty(),
        plan_label,
        buckets,
    }
}

/// 第 1 层：官方 `agent about --format json`（获取登录态与套餐名）。
async fn probe_agent_about() -> (bool, Option<String>) {
    let Some(bin) = find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES) else {
        return (false, None);
    };
    let Ok(out) = run_short(&bin, &["about", "--format", "json"], None, &[], CLI_TIMEOUT).await
    else {
        return (false, None);
    };
    if !out.success {
        return (false, None);
    }
    parse_agent_about(&out.stdout)
}

pub(super) fn parse_agent_about(raw: &str) -> (bool, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return (false, None);
    };
    let email = val
        .get("userEmail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tier = val
        .get("subscriptionTier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (email.is_some() || tier.is_some(), tier)
}

/// 第 2 层（隔离可替换）：严格只读打开本机 Cursor IDE `state.vscdb`，读取访问令牌。
async fn read_cursor_ide_token() -> Option<String> {
    let db_path = cursor_state_db_path()?;
    if !db_path.is_file() {
        return None;
    }
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(Duration::from_millis(1500));
    let pool: SqlitePool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(2))
        .connect_with(options)
        .await
        .ok()?;
    let row: Option<(String,)> =
        sqlx::query_as("SELECT value FROM ItemTable WHERE key = 'cursorAuth/accessToken' LIMIT 1")
            .fetch_optional(&pool)
            .await
            .ok()?;
    pool.close().await;
    row.map(|(v,)| v.trim().trim_matches('"').to_owned())
        .filter(|v| !v.is_empty())
}

fn cursor_state_db_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
        )
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA")?;
        Some(
            PathBuf::from(appdata)
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(
            base.join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
        )
    }
}

/// 第 2 层请求：通过 `curl -K -` 经 stdin 传入 Bearer 头（令牌绝不出现在进程命令行参数中）。
async fn fetch_cursor_period_usage(token: &str) -> Option<String> {
    if token.contains(['\r', '\n', '"']) {
        return None;
    }
    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--fail",
        "--max-time",
        &HTTP_TIMEOUT_SECS.to_string(),
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "-d",
        "{}",
        "-K",
        "-",
        USAGE_ENDPOINT,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let cfg = format!("header = \"Authorization: Bearer {token}\"\n");
        let _ = stdin.write_all(cfg.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(
        Duration::from_secs(HTTP_TIMEOUT_SECS + 2),
        child.wait_with_output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// 第 2 层解析：将 Cursor `GetCurrentPeriodUsage` 响应映射为标准 `QuotaBucket`。
pub(super) fn parse_cursor_period_usage(raw: &str) -> Vec<QuotaBucket> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let resets_at = val.get("billingCycleEnd").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| i64::from_str(s.trim()).ok()))
    });
    let mut buckets = Vec::new();
    if let Some(plan) = val.get("planUsage").filter(|v| v.is_object()) {
        let remaining_cents = plan.get("remaining").and_then(Value::as_i64);
        let limit_cents = plan.get("limit").and_then(Value::as_i64);
        let used_pct = plan
            .get("totalPercentUsed")
            .and_then(Value::as_f64)
            .or_else(|| match (remaining_cents, limit_cents) {
                (Some(rem), Some(lim)) if lim > 0 => Some((1.0 - rem as f64 / lim as f64) * 100.0),
                _ => None,
            });
        let detail = match (remaining_cents, limit_cents) {
            (Some(rem), Some(lim)) if lim > 0 => Some(format!(
                "剩余 ${:.2} / ${:.2}",
                (rem.max(0) as f64) / 100.0,
                (lim as f64) / 100.0
            )),
            _ => None,
        };
        if used_pct.is_some() || detail.is_some() {
            buckets.push(make_official_bucket(
                "本账期套餐",
                used_pct.map(used_to_remaining),
                resets_at,
                detail,
            ));
        }
        if let Some(auto_used) = plan.get("autoPercentUsed").and_then(Value::as_f64)
            && auto_used > 0.0
        {
            buckets.push(make_official_bucket(
                "Auto 额度",
                Some(used_to_remaining(auto_used)),
                resets_at,
                None,
            ));
        }
        if let Some(api_used) = plan.get("apiPercentUsed").and_then(Value::as_f64)
            && api_used > 0.0
        {
            buckets.push(make_official_bucket(
                "API 额度",
                Some(used_to_remaining(api_used)),
                resets_at,
                None,
            ));
        }
    }
    if let Some(spend) = val.get("spendLimitUsage").filter(|v| v.is_object())
        && spend.get("enabled").and_then(Value::as_bool) == Some(true)
    {
        let used = spend.get("used").and_then(Value::as_i64).unwrap_or(0);
        let limit = spend.get("limit").and_then(Value::as_i64);
        let (rem_pct, detail) = match limit {
            Some(lim) if lim > 0 => {
                let pct = ((lim - used).max(0) as f64 / lim as f64 * 100.0).round() as u8;
                (
                    Some(pct.min(100)),
                    Some(format!(
                        "已用 ${:.2} / ${:.2}",
                        (used.max(0) as f64) / 100.0,
                        (lim as f64) / 100.0
                    )),
                )
            }
            _ => (
                None,
                Some(format!("已用 ${:.2}", (used.max(0) as f64) / 100.0)),
            ),
        };
        buckets.push(make_official_bucket("按量上限", rem_pct, resets_at, detail));
    }
    buckets
}

fn used_to_remaining(used_pct: f64) -> u8 {
    (100.0 - used_pct).round().clamp(0.0, 100.0) as u8
}

fn make_official_bucket(
    label: &str,
    remaining_percent: Option<u8>,
    resets_at: Option<i64>,
    detail: Option<String>,
) -> QuotaBucket {
    QuotaBucket {
        label: label.to_owned(),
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agent_about_and_period_usage() {
        let (logged_in, tier) = parse_agent_about(
            r#"{"subscriptionTier":"Team","userEmail":"dev@example.com","cliVersion":"2026.12"}"#,
        );
        assert!(logged_in);
        assert_eq!(tier.as_deref(), Some("Team"));

        let sample = r#"{
          "billingCycleEnd": "1789718953000",
          "planUsage": {
            "totalSpend": 1516,
            "remaining": 484,
            "limit": 2000,
            "autoPercentUsed": 12.5,
            "apiPercentUsed": 4.0,
            "totalPercentUsed": 75.8
          },
          "spendLimitUsage": { "enabled": true, "used": 250, "limit": 1000 }
        }"#;
        let buckets = parse_cursor_period_usage(sample);
        assert_eq!(buckets.len(), 4);
        assert_eq!(buckets[0].label, "本账期套餐");
        assert_eq!(buckets[0].remaining_percent, Some(24));
        assert_eq!(buckets[0].resets_at, Some(1_789_718_953_000));
        assert_eq!(buckets[0].detail.as_deref(), Some("剩余 $4.84 / $20.00"));
        assert_eq!(buckets[3].label, "按量上限");
        assert_eq!(buckets[3].remaining_percent, Some(75));
    }
}
