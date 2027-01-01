//! Claude Code 自定义网关 `/v1/usage` 通用兜底额度探测：
//! 仅当官方 `get_usage` 明确不可用（如 `ANTHROPIC_AUTH_TOKEN` / `api_key` 中转模式）且标准配置中存在
//! 非官方 `ANTHROPIC_BASE_URL` 与凭证时触发；不硬编码私有域名，不读取第三方工具内部数据库。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use mesh_protocol::QuotaBucket;
use reqwest::{Client, StatusCode, redirect};
use serde_json::Value;
use url::Url;

use crate::claude::usage::{CLAUDE_WINDOW_META, parse_valid_utilization};
use crate::quota::{
    fraction_to_remaining_opt, parse_reset_timestamp, quota_bucket, used_to_remaining_opt,
};

/// 严格收口在 `QUOTA_TOTAL_TIMEOUT`（10s）内，避免慢网关拖垮整体额度刷新。
pub(super) const GATEWAY_USAGE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_SETTINGS_FILE_BYTES: u64 = 512 * 1024;
const MAX_GATEWAY_USAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CustomGatewayConfig {
    pub usage_url: Url,
    pub auth_token: Option<String>,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GatewayUsageOutcome {
    Buckets(Vec<QuotaBucket>),
    Unsupported,
    TransientError,
}

#[derive(Default)]
struct RawClaudeEnv {
    base_url: Option<String>,
    auth_token: Option<String>,
    api_key: Option<String>,
}

fn clean_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn sanitize_header_secret(raw: Option<String>) -> Option<String> {
    let val = raw?;
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn is_official_anthropic_host(host: &str) -> bool {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    normalized == "anthropic.com"
        || normalized.ends_with(".anthropic.com")
        || normalized == "claude.ai"
        || normalized.ends_with(".claude.ai")
}

/// 将标准 `ANTHROPIC_BASE_URL` 规范化为 `{base}/v1/usage`；拒绝官方域名、非 HTTP(S) 协议与内嵌凭据。
pub(super) fn build_gateway_usage_url(raw_base: &str) -> Option<Url> {
    let trimmed = raw_base.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if is_official_anthropic_host(host) {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    let next_path = if let Some(prefix) = path.strip_suffix("/v1/messages") {
        format!("{prefix}/v1/usage")
    } else if path.ends_with("/v1") {
        format!("{path}/usage")
    } else if path.is_empty() {
        "/v1/usage".to_owned()
    } else {
        format!("{path}/v1/usage")
    };
    url.set_path(&next_path);
    Some(url)
}

fn read_settings_env(path: &Path) -> RawClaudeEnv {
    let Ok(meta) = std::fs::metadata(path) else {
        return RawClaudeEnv::default();
    };
    if !meta.is_file() || meta.len() > MAX_SETTINGS_FILE_BYTES {
        return RawClaudeEnv::default();
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return RawClaudeEnv::default();
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return RawClaudeEnv::default();
    };
    let Some(env) = json.get("env").and_then(Value::as_object) else {
        return RawClaudeEnv::default();
    };
    RawClaudeEnv {
        base_url: clean_non_empty(env.get("ANTHROPIC_BASE_URL").and_then(Value::as_str)),
        auth_token: clean_non_empty(env.get("ANTHROPIC_AUTH_TOKEN").and_then(Value::as_str)),
        api_key: clean_non_empty(env.get("ANTHROPIC_API_KEY").and_then(Value::as_str)),
    }
}

fn default_claude_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".claude"))
}

pub(super) fn resolve_custom_gateway_from_sources(
    env_base: Option<String>,
    env_auth_token: Option<String>,
    env_api_key: Option<String>,
    config_dir: Option<&Path>,
) -> Option<CustomGatewayConfig> {
    let local_env = config_dir
        .map(|d| read_settings_env(&d.join("settings.local.json")))
        .unwrap_or_default();
    let user_env = config_dir
        .map(|d| read_settings_env(&d.join("settings.json")))
        .unwrap_or_default();

    let base_raw = env_base
        .and_then(|v| clean_non_empty(Some(&v)))
        .or(local_env.base_url)
        .or(user_env.base_url)?;
    let usage_url = build_gateway_usage_url(&base_raw)?;

    let auth_token = sanitize_header_secret(
        env_auth_token
            .and_then(|v| clean_non_empty(Some(&v)))
            .or(local_env.auth_token)
            .or(user_env.auth_token),
    );
    let api_key = sanitize_header_secret(
        env_api_key
            .and_then(|v| clean_non_empty(Some(&v)))
            .or(local_env.api_key)
            .or(user_env.api_key),
    );
    if auth_token.is_none() && api_key.is_none() {
        return None;
    }
    Some(CustomGatewayConfig {
        usage_url,
        auth_token,
        api_key,
    })
}

/// 按 Claude Code 官方配置优先级解析自定义网关地址与凭证：进程环境变量 > `settings.local.json` > `settings.json`。
pub(super) fn resolve_custom_gateway_config(
    config_dir: Option<&Path>,
) -> Option<CustomGatewayConfig> {
    let owned_dir = config_dir
        .map(Path::to_path_buf)
        .or_else(default_claude_config_dir);
    resolve_custom_gateway_from_sources(
        std::env::var("ANTHROPIC_BASE_URL").ok(),
        std::env::var("ANTHROPIC_AUTH_TOKEN").ok(),
        std::env::var("ANTHROPIC_API_KEY").ok(),
        owned_dir.as_deref(),
    )
}

fn shared_rustls_config() -> Result<rustls::ClientConfig, String> {
    static SHARED_TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    SHARED_TLS
        .get_or_init(|| {
            // 与工作区保持一致，使用纯 Rust/汇编 ring 加密后端（不依赖 aws-lc-rs / CMake）。
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Ok(rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| format!("初始化网关探测 TLS 协议失败: {err}"))?
                .with_root_certificates(roots)
                .with_no_client_auth())
        })
        .clone()
}

fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn build_gateway_client(url: &Url, timeout: Duration) -> Result<Client, String> {
    let tls = shared_rustls_config()?;
    let mut builder = Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(timeout)
        .timeout(timeout)
        // 禁止自动跟随重定向，防止鉴权头被意外转发至第三方主机。
        .redirect(redirect::Policy::none());
    if is_loopback_url(url) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|err| format!("构造网关探测 HTTP 客户端失败: {err}"))
}

#[derive(Clone, Copy)]
enum GatewayUnit {
    PercentUsed,
    RatioUsed,
    PercentRemaining,
    RatioRemaining,
}

fn parse_unit(val: Option<&str>) -> GatewayUnit {
    match val
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "ratio" | "fraction" | "ratio_used" | "fraction_used" => GatewayUnit::RatioUsed,
        "percent_remaining" | "remaining_percent" => GatewayUnit::PercentRemaining,
        "remaining_ratio" | "remaining_fraction" | "ratio_remaining" | "fraction_remaining" => {
            GatewayUnit::RatioRemaining
        }
        _ => GatewayUnit::PercentUsed,
    }
}

fn lookup_window<'a>(payload: &'a Value, id: &str) -> Option<&'a Value> {
    payload
        .get(id)
        .or_else(|| match id {
            "five_hour" => payload.get("5h"),
            "seven_day" => payload.get("7d"),
            _ => None,
        })
        .filter(|v| v.is_object())
}

fn compute_remaining_percent(win: &Value, unit: GatewayUnit) -> Option<u8> {
    if let Some(pct) = parse_valid_utilization(win.get("used_percentage")) {
        return used_to_remaining_opt(pct);
    }
    let raw = parse_valid_utilization(
        win.get("utilization")
            .or_else(|| win.get("used_percent"))
            .or_else(|| win.get("remaining_percent")),
    )?;
    if win.get("utilization").is_none()
        && win.get("used_percent").is_none()
        && win.get("remaining_percent").is_some()
    {
        return raw.is_finite().then(|| raw.round().clamp(0.0, 100.0) as u8);
    }
    match unit {
        GatewayUnit::PercentUsed => used_to_remaining_opt(raw),
        GatewayUnit::RatioUsed => used_to_remaining_opt(raw * 100.0),
        GatewayUnit::PercentRemaining => {
            raw.is_finite().then(|| raw.round().clamp(0.0, 100.0) as u8)
        }
        GatewayUnit::RatioRemaining => fraction_to_remaining_opt(raw),
    }
}

/// 解析自定义网关 `/v1/usage` 响应中的标准时间窗（`five_hour` / `seven_day` 等），并过滤已过期桶。
pub(super) fn parse_gateway_usage_response(val: &Value, now_ms: i64) -> Vec<QuotaBucket> {
    let payload = val
        .get("rate_limits")
        .filter(|v| v.is_object())
        .or_else(|| val.get("data").filter(|v| v.is_object()))
        .unwrap_or(val);
    let unit = parse_unit(
        payload
            .get("unit")
            .or_else(|| val.get("unit"))
            .and_then(Value::as_str),
    );
    let mut buckets = Vec::new();
    for &(id, scope, mins, label) in CLAUDE_WINDOW_META {
        let Some(win) = lookup_window(payload, id) else {
            continue;
        };
        let Some(remaining) = compute_remaining_percent(win, unit) else {
            continue;
        };
        let resets_at = parse_reset_timestamp(
            win.get("resets_at")
                .or_else(|| win.get("resetsAt"))
                .or_else(|| win.get("reset")),
        );
        if resets_at.is_some_and(|ts| ts <= now_ms) {
            continue;
        }
        buckets.push(quota_bucket(
            id,
            scope,
            Some(mins),
            label,
            Some(remaining),
            resets_at,
            None,
        ));
    }
    buckets
}

fn is_unsupported_status(status: StatusCode) -> bool {
    status.is_redirection()
        || matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::METHOD_NOT_ALLOWED
                | StatusCode::GONE
                | StatusCode::NOT_IMPLEMENTED
        )
}

/// 向自定义网关 `{base}/v1/usage` 发起单次有界只读探测；不支持（404/401/3xx）静默返回 `Unsupported`。
pub(super) async fn probe_gateway_usage(
    cfg: &CustomGatewayConfig,
    timeout: Duration,
) -> GatewayUsageOutcome {
    if timeout.is_zero() {
        return GatewayUsageOutcome::TransientError;
    }
    let Ok(client) = build_gateway_client(&cfg.usage_url, timeout) else {
        return GatewayUsageOutcome::TransientError;
    };
    let mut req = client
        .get(cfg.usage_url.clone())
        .header("Accept", "application/json");
    if let Some(token) = cfg.auth_token.as_deref() {
        req = req.bearer_auth(token);
        if let Some(key) = cfg.api_key.as_deref() {
            req = req.header("x-api-key", key);
        }
    } else if let Some(key) = cfg.api_key.as_deref() {
        req = req.header("x-api-key", key).bearer_auth(key);
    }

    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            tracing::debug!(
                host = cfg.usage_url.host_str().unwrap_or(""),
                error = %err,
                "自定义 Claude 网关 /v1/usage 请求失败"
            );
            return GatewayUsageOutcome::TransientError;
        }
    };
    let status = resp.status();
    if status != StatusCode::OK {
        return if is_unsupported_status(status) {
            GatewayUsageOutcome::Unsupported
        } else {
            GatewayUsageOutcome::TransientError
        };
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_GATEWAY_USAGE_BYTES as u64)
    {
        return GatewayUsageOutcome::Unsupported;
    }

    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return GatewayUsageOutcome::TransientError;
        };
        if body.len().saturating_add(chunk.len()) > MAX_GATEWAY_USAGE_BYTES {
            return GatewayUsageOutcome::Unsupported;
        }
        body.extend_from_slice(&chunk);
    }
    let Ok(json) = serde_json::from_slice::<Value>(&body) else {
        return GatewayUsageOutcome::Unsupported;
    };
    let buckets = parse_gateway_usage_response(&json, crate::quota::now_epoch_ms());
    if buckets.is_empty() {
        GatewayUsageOutcome::Unsupported
    } else {
        GatewayUsageOutcome::Buckets(buckets)
    }
}

#[cfg(test)]
#[path = "gateway_usage_tests.rs"]
mod tests;
