//! OpenAI Codex 官方额度探测与实时推送缓存：
//! - 先检查 `codex login status`；若为纯 API Key 登录态或自定义代理路由则干净跳过额度探测；
//! - 经 `codex app-server --stdio` 并发调用 `account/read`、`config/read` 与 `account/rateLimits/read`；
//! - 解析 `rateLimitsByLimitId` 优先取 `limitId == "codex"`，实时响应 `planType` 优先于本地缓存；
//! - 消费会话中推送的 `account/rateLimits/updated` 增量刷新进程内缓存，减少冗余探活。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use mesh_protocol::QuotaBucket;
use serde_json::{Map, Value, json};

use crate::codex::{find_codex_bin, with_probe_rpc};
use crate::process::{run_short, strip_noise};
use crate::quota::{
    FIVE_HOUR_MINS, SEVEN_DAY_MINS, THIRTY_DAY_MINS, logged_out_quota, now_epoch_ms,
    parse_reset_timestamp, quota_bucket, transient_quota_failure, used_to_remaining_opt,
};
use crate::traits::ProviderQuotaSnapshot;

/// 内层预算严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s）：状态 3s + RPC 探测 6s <= 9s。
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// 进程内实时额度缓存有效期：有效期内免冷启 `app-server` 重复探活。
const LIVE_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct RateLimitCache {
    merged_raw: Value,
    snapshot: ProviderQuotaSnapshot,
    updated_at: Option<Instant>,
}

/// 归属于 `CodexDriver` 实例的实时额度缓存（零全局静态态，登出/切 API Key 时显式清空）。
#[derive(Default)]
pub(super) struct CodexQuotaCache {
    slot: Mutex<Option<RateLimitCache>>,
}

impl CodexQuotaCache {
    /// 合并并缓存来自 `account/rateLimits/updated` 的实时推送（局部字段更新，忽略非 `codex` 子限额）。
    pub(super) fn observe_rate_limits_updated(&self, params: &Value) -> bool {
        let Some(incoming) = select_codex_limit_snapshot(params) else {
            return false;
        };
        let Ok(mut guard) = self.slot.lock() else {
            return false;
        };
        let merged = match guard.as_ref() {
            Some(prev) => merge_rate_limit_values(&prev.merged_raw, incoming),
            None => incoming.clone(),
        };
        let (plan, mut buckets) = parse_codex_rate_limits(&merged);
        let now_ms = now_epoch_ms();
        buckets.retain(|b| b.resets_at.is_none_or(|ts| ts > now_ms));
        if buckets.is_empty() && plan.is_none() {
            return false;
        }
        let prev_plan = guard.as_ref().and_then(|c| c.snapshot.plan_label.clone());
        let snapshot = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: plan.or(prev_plan),
            buckets,
            checked_at: Some(now_ms),
            stale: None,
            transient_failure: false,
            confirmed_logged_out: false,
        };
        *guard = Some(RateLimitCache {
            merged_raw: merged,
            snapshot,
            updated_at: Some(Instant::now()),
        });
        true
    }

    /// 读取有效期内的实时额度缓存快照，并自动淘汰已跨过 `resets_at` 的过期窗口。
    pub(super) fn cached_snapshot(&self, max_age: Duration) -> Option<ProviderQuotaSnapshot> {
        let mut guard = self.slot.lock().ok()?;
        let cached = guard.as_mut()?;
        if !cached.updated_at.is_some_and(|at| at.elapsed() <= max_age) {
            return None;
        }
        let now_ms = now_epoch_ms();
        let before_len = cached.snapshot.buckets.len();
        cached
            .snapshot
            .buckets
            .retain(|b| b.resets_at.is_none_or(|ts| ts > now_ms));
        // 任一额度桶（如 5h 窗口）跨过 resets_at 即令缓存失效，防止 30s 内隐藏已重置窗口。
        if cached.snapshot.buckets.len() < before_len {
            cached.updated_at = None;
            return None;
        }
        Some(cached.snapshot.clone())
    }

    fn store_fresh(&self, raw: &Value, snapshot: &ProviderQuotaSnapshot) {
        // 全过期过滤后若桶为空，绝不写入 30s TTL 锁死掩盖后续新鲜额度。
        if snapshot.buckets.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.slot.lock() {
            *guard = Some(RateLimitCache {
                merged_raw: raw.clone(),
                snapshot: snapshot.clone(),
                updated_at: Some(Instant::now()),
            });
        }
    }

    /// 使进程内短周期免探活 TTL 失效（强制下一次 `probe_quota` 走 CLI 实探，但不提前销毁会话推送的桶）。
    pub(super) fn invalidate_ttl(&self) {
        if let Ok(mut guard) = self.slot.lock()
            && let Some(entry) = guard.as_mut()
        {
            entry.updated_at = None;
        }
    }

    /// 显式清空实时额度缓存（明确登出、切至 API Key 或卸载 CLI 时调用，杜绝跨账号串数据）。
    pub(super) fn clear(&self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

pub(super) async fn probe_codex_quota(cache: &CodexQuotaCache) -> ProviderQuotaSnapshot {
    let Ok(bin) = find_codex_bin() else {
        cache.clear();
        return logged_out_quota();
    };
    match run_short(&bin, &["login", "status"], STATUS_TIMEOUT).await {
        Ok(out) => {
            let stdout_low = strip_noise(&out.stdout).to_ascii_lowercase();
            let stderr_low = strip_noise(&out.stderr).to_ascii_lowercase();
            let primary = if stdout_low.trim().is_empty() {
                &stderr_low
            } else {
                &stdout_low
            };
            if !out.success
                && (stdout_low.contains("not logged in") || stderr_low.contains("not logged in"))
            {
                cache.clear();
                return logged_out_quota();
            }
            if out.success && stdout_low.contains("not logged in") {
                cache.clear();
                return logged_out_quota();
            }
            if is_api_key_login_status(primary) {
                cache.clear();
                return api_key_skip_snapshot();
            }
            if !out.success {
                return transient_quota_failure();
            }
        }
        Err(_) => return transient_quota_failure(),
    }

    // 刚收到会话内 `account/rateLimits/updated` 实时推送时，直接复用最新缓存避免冷起 `app-server`。
    if let Some(cached) = cache.cached_snapshot(LIVE_CACHE_TTL) {
        return cached;
    }

    with_probe_rpc(&bin, PROBE_TIMEOUT, async |rpc| {
        let (acct, limits, cfg) = tokio::join!(
            rpc.call(
                "account/read",
                json!({ "refreshToken": false }),
                Some(RPC_TIMEOUT),
            ),
            rpc.call("account/rateLimits/read", json!({}), Some(RPC_TIMEOUT)),
            rpc.call("config/read", json!({}), Some(RPC_TIMEOUT)),
        );
        finalize_codex_rpc_quota(cache, acct.ok(), limits.ok(), cfg.ok())
    })
    .await
    .unwrap_or(ProviderQuotaSnapshot {
        logged_in: true,
        transient_failure: true,
        ..ProviderQuotaSnapshot::default()
    })
}

/// 汇总 `account/read`、`account/rateLimits/read` 与 `config/read` 探测结果。
/// 识别 `account: null` 登出态并淘汰已过 `resets_at` 窗口；额度接口失败标 `transient_failure: true` 保旧。
pub(super) fn finalize_codex_rpc_quota(
    cache: &CodexQuotaCache,
    acct: Option<Value>,
    limits: Option<Value>,
    cfg: Option<Value>,
) -> ProviderQuotaSnapshot {
    if is_api_key_account(acct.as_ref()) {
        cache.clear();
        return api_key_skip_snapshot();
    }
    if is_logged_out_account(acct.as_ref()) {
        cache.clear();
        return logged_out_quota();
    }
    if should_skip_quota_probe(acct.as_ref(), cfg.as_ref()) {
        cache.clear();
        return custom_proxy_skip_snapshot(acct.as_ref().and_then(parse_codex_plan));
    }
    let acct_plan = acct.as_ref().and_then(parse_codex_plan);
    let now_ms = now_epoch_ms();
    let (limits_plan, mut buckets) = limits
        .as_ref()
        .map(parse_codex_rate_limits)
        .unwrap_or((None, Vec::new()));
    buckets.retain(|b| b.resets_at.is_none_or(|ts| ts > now_ms));
    let snap = ProviderQuotaSnapshot {
        logged_in: true,
        plan_label: pick_preferred_plan_label(limits_plan, acct_plan),
        buckets,
        checked_at: Some(now_ms),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    };
    let Some(raw_limits) = limits.as_ref() else {
        return ProviderQuotaSnapshot {
            logged_in: true,
            transient_failure: true,
            checked_at: None,
            ..snap
        };
    };
    let Some(selected) = select_codex_limit_snapshot(raw_limits) else {
        return ProviderQuotaSnapshot {
            logged_in: true,
            transient_failure: true,
            checked_at: None,
            ..snap
        };
    };
    let has_limit_buckets = selected.get("primary").is_some_and(Value::is_object)
        || selected.get("secondary").is_some_and(Value::is_object);
    if !has_limit_buckets && snap.buckets.is_empty() {
        return ProviderQuotaSnapshot {
            logged_in: true,
            transient_failure: true,
            checked_at: None,
            ..snap
        };
    }
    cache.store_fresh(selected, &snap);
    snap
}

fn is_api_key_account(acct: Option<&Value>) -> bool {
    let Some(acct) = acct else {
        return false;
    };
    acct.pointer("/account/type")
        .or_else(|| acct.get("authMode"))
        .or_else(|| acct.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("apiKey") || t.eq_ignore_ascii_case("api_key"))
}

fn is_logged_out_account(acct: Option<&Value>) -> bool {
    acct.is_some_and(|val| val.get("account").is_some_and(Value::is_null))
}

/// 严格解析 HTTPS URL 的主机名与端口，仅放行 OpenAI 官方域（防御前缀伪装与 userinfo 欺骗）。
fn is_official_openai_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let Some(scheme_end) = trimmed.find("://") else {
        return false;
    };
    if !trimmed[..scheme_end].eq_ignore_ascii_case("https") {
        return false;
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.contains('[')
    {
        return false;
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(p) = port
        && p.parse::<u16>().ok() != Some(443)
    {
        return false;
    }
    host.eq_ignore_ascii_case("api.openai.com") || host.eq_ignore_ascii_case("chatgpt.com")
}

/// 优先返回实时额度响应的套餐名，排除空值与 `Unknown` 占位。
pub(super) fn pick_preferred_plan_label(
    live_limits_plan: Option<String>,
    account_plan: Option<String>,
) -> Option<String> {
    let valid = |p: String| (!p.is_empty() && !p.eq_ignore_ascii_case("unknown")).then_some(p);
    live_limits_plan
        .and_then(valid)
        .or_else(|| account_plan.and_then(valid))
}

/// 判断是否应跳过官方订阅配额探测（纯 `OPENAI_API_KEY` 登录态或自定义非 OpenAI `base_url`）。
pub(super) fn should_skip_quota_probe(acct: Option<&Value>, cfg: Option<&Value>) -> bool {
    if is_api_key_account(acct) {
        return true;
    }
    if let Some(cfg) = cfg {
        let active_provider = cfg
            .pointer("/config/model_provider")
            .or_else(|| cfg.get("model_provider"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let active_provider_url = active_provider.and_then(|name| {
            cfg.pointer("/config/model_providers")
                .or_else(|| cfg.get("model_providers"))
                .and_then(|mp| mp.get(name))
                .and_then(|p| p.get("base_url"))
        });
        let base_url = cfg
            .pointer("/config/base_url")
            .or_else(|| cfg.get("base_url"))
            .or(active_provider_url)
            .or_else(|| cfg.pointer("/config/model_providers/openai/base_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(url) = base_url
            && !is_official_openai_base_url(url)
        {
            return true;
        }
    }
    false
}

pub(super) fn is_api_key_login_status(lower_output: &str) -> bool {
    (lower_output.contains("using an api key")
        || lower_output.contains("using api key")
        || lower_output.contains("logged in using openai_api_key"))
        && !lower_output.contains("chatgpt")
}

fn api_key_skip_snapshot() -> ProviderQuotaSnapshot {
    custom_proxy_skip_snapshot(Some("API 密钥".into()))
}

fn custom_proxy_skip_snapshot(plan_label: Option<String>) -> ProviderQuotaSnapshot {
    ProviderQuotaSnapshot {
        logged_in: true,
        plan_label,
        buckets: Vec::new(),
        checked_at: Some(now_epoch_ms()),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    }
}

pub(super) fn parse_codex_plan(acct: &Value) -> Option<String> {
    let raw = acct
        .pointer("/account/planType")
        .or_else(|| acct.get("planType"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("unknown") {
        return None;
    }
    Some(format_plan_name(raw))
}

/// 优先从 `rateLimitsByLimitId.codex` 选取主限额，兼容旧版单一 `rateLimits` 或扁平对象；
/// 若选中的对象带有非 `"codex"` 的 `limitId`，则视为模型专属子限额直接忽略。
pub(super) fn select_codex_limit_snapshot(res: &Value) -> Option<&Value> {
    if let Some(by_id) = res.get("rateLimitsByLimitId").and_then(Value::as_object) {
        if let Some(codex) = by_id.get("codex").filter(|v| v.is_object()) {
            return Some(codex);
        }
        if !res.get("rateLimits").is_some_and(Value::is_object) {
            return None;
        }
    }
    let selected = res
        .get("rateLimits")
        .filter(|v| v.is_object())
        .or_else(|| res.is_object().then_some(res))?;
    if let Some(limit_id) = selected
        .get("limitId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && limit_id != "codex"
    {
        return None;
    }
    Some(selected)
}

pub(super) fn parse_codex_rate_limits(res: &Value) -> (Option<String>, Vec<QuotaBucket>) {
    let Some(root) = select_codex_limit_snapshot(res) else {
        return (None, Vec::new());
    };
    let raw_plan = root
        .get("planType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
    let is_monthly_plan =
        raw_plan.is_some_and(|p| p.eq_ignore_ascii_case("free") || p.eq_ignore_ascii_case("go"));
    let plan = raw_plan.map(format_plan_name);

    let mut buckets = Vec::new();
    let defaults = [
        (
            "primary",
            if is_monthly_plan {
                THIRTY_DAY_MINS
            } else {
                FIVE_HOUR_MINS
            },
        ),
        ("secondary", SEVEN_DAY_MINS),
    ];
    for (field, default_mins) in defaults {
        let Some(win) = root.get(field).filter(|v| v.is_object()) else {
            continue;
        };
        let window_mins = win
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .filter(|&m| m > 0)
            .unwrap_or(default_mins);
        let id = match window_mins {
            FIVE_HOUR_MINS => "five_hour".to_owned(),
            SEVEN_DAY_MINS => "seven_day".to_owned(),
            THIRTY_DAY_MINS => "monthly".to_owned(),
            mins => format!("window_{mins}m"),
        };
        let label = format_window_mins(window_mins);
        let remaining_percent = win
            .get("usedPercent")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .and_then(used_to_remaining_opt);
        let resets_at = parse_reset_timestamp(win.get("resetsAt").or_else(|| win.get("resets_at")));
        buckets.push(quota_bucket(
            id,
            "global",
            Some(window_mins),
            label,
            remaining_percent,
            resets_at,
            None,
        ));
    }
    (plan, buckets)
}

/// 深度合并局部字段更新，保留 `primary`/`secondary` 中未被本次推送覆盖的 `resetsAt` 与窗口时长。
fn merge_rate_limit_values(previous: &Value, incoming: &Value) -> Value {
    let mut out = previous.as_object().cloned().unwrap_or_else(Map::new);
    if let Some(inc) = incoming.as_object() {
        for (k, v) in inc {
            if v.is_null() {
                continue;
            }
            if let (Some(prev_val), true) = (out.get(k), v.is_object())
                && prev_val.is_object()
            {
                out.insert(k.clone(), merge_rate_limit_values(prev_val, v));
            } else {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn format_plan_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "free" => "Free".into(),
        "go" => "Go".into(),
        "plus" => "Plus".into(),
        "pro" => "Pro".into(),
        "prolite" => "Pro Lite".into(),
        "promax" => "Pro Max".into(),
        "team" => "Team".into(),
        "business" => "Business".into(),
        "enterprise" => "Enterprise".into(),
        "edu" => "Edu".into(),
        _ => {
            let mut chars = raw.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn format_window_mins(mins: u64) -> String {
    if mins == FIVE_HOUR_MINS {
        "5 小时".into()
    } else if mins == SEVEN_DAY_MINS {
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

    #[test]
    fn account_ok_but_rate_limits_failed_returns_transient_failure() {
        let cache = CodexQuotaCache::default();
        let snap = finalize_codex_rpc_quota(
            &cache,
            Some(json!({ "account": { "type": "chatgpt", "planType": "pro" } })),
            None,
            None,
        );
        assert!(snap.logged_in);
        assert!(
            snap.transient_failure,
            "额度接口失败必须标 transient_failure，禁止以空桶抹除有效旧缓存"
        );
        assert!(snap.checked_at.is_none());
        assert!(snap.buckets.is_empty());
    }
}
