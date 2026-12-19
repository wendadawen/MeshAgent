//! Claude Code 官方登录态与会话流实时限额探测：
//! - 登录态来自官方 `claude auth status --json`（不触碰钥匙串与未公开内部接口）；
//! - 5 小时 / 7 天官方限额窗口来自 Claude Code 对话流中原生上报的 `rate_limits` / `rate_limit_event`。

use std::sync::Mutex;
use std::time::Duration;

use mesh_protocol::QuotaBucket;
use serde_json::Value;

use crate::claude::find_claude_bin;
use crate::claude::probe::{ClaudeInitCache, ProbeSnapshot, run_lightweight_probe};
use crate::claude::usage::{
    CLAUDE_WINDOW_META, parse_valid_utilization, scoped_seven_day_bucket_meta,
};
use crate::process::run_short;
use crate::quota::{
    logged_out_quota, normalize_epoch_ms, now_epoch_ms, quota_bucket, transient_quota_failure,
    used_to_remaining,
};
use crate::traits::ProviderQuotaSnapshot;

/// 严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s）：状态检查 3s + 轻量探针余量共 <= 10s。
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const QUOTA_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct CachedQuotaState {
    buckets: Vec<QuotaBucket>,
    /// 最近一次写入非空额度桶的真实毫秒时间戳，供 `get_usage` 失败时如实回填 `checked_at`（绝不伪造 `now`）。
    updated_at: Option<i64>,
}

/// 归属于 `ClaudeDriver` 实例的流式限额缓存（零全局静态态，多实例与单测完全隔离）。
#[derive(Default)]
pub(super) struct ClaudeQuotaCache {
    state: Mutex<CachedQuotaState>,
    overage_name: Mutex<Option<String>>,
}

impl ClaudeQuotaCache {
    /// 记录或清空 `get_usage` 探测到的模型超额桶展示名，供流式 `seven_day_overage_included` 对齐同一行。
    pub(super) fn set_overage_name(&self, name: Option<String>) {
        if let Ok(mut guard) = self.overage_name.lock() {
            *guard = name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        }
    }

    /// 合并外部来源（如官方 `get_usage` 控制回包）解析出的结构化额度桶，并记录真实写入时间。
    pub(super) fn record_buckets(&self, incoming: Vec<QuotaBucket>) {
        if incoming.is_empty() {
            return;
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        for item in incoming {
            if let Some(existing) = guard.buckets.iter_mut().find(|b| {
                (item.id.is_some() && b.id == item.id)
                    || (item.id.is_none() && b.label == item.label)
            }) {
                *existing = item;
            } else {
                guard.buckets.push(item);
            }
        }
        guard.updated_at = Some(now_epoch_ms());
    }

    /// 清空全部缓存额度桶、更新时间与模型超额桶名称（明确登出或切换账号时调用）。
    pub(super) fn clear(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.buckets.clear();
            guard.updated_at = None;
        }
        if let Ok(mut name) = self.overage_name.lock() {
            *name = None;
        }
    }

    /// 按窗口标签增量合并更新（收到单窗口 `rate_limit_event` 时保留其余窗口，不整表抹除）。
    pub(super) fn record_msg(&self, msg: &Value) {
        let overage = self.overage_name.lock().ok().and_then(|g| g.clone());
        let incoming = parse_claude_rate_limits_with_overage(msg, overage.as_deref());
        self.record_buckets(incoming);
    }

    /// 读取有效窗口快照及其最近真实更新时间：未登录时清空；已超过 `resets_at` 的陈旧窗口自动淘汰。
    pub(super) fn snapshot_with_timestamp(
        &self,
        logged_in: bool,
    ) -> (Vec<QuotaBucket>, Option<i64>) {
        let Ok(mut guard) = self.state.lock() else {
            return (Vec::new(), None);
        };
        if !logged_in {
            guard.buckets.clear();
            guard.updated_at = None;
            return (Vec::new(), None);
        }
        let now_ms = now_epoch_ms();
        guard
            .buckets
            .retain(|b| b.resets_at.is_none_or(|ts| ts > now_ms));
        if guard.buckets.is_empty() {
            guard.updated_at = None;
        }
        (guard.buckets.clone(), guard.updated_at)
    }

    /// 读取有效窗口快照：未登录时清空不返回；已超过 `resets_at` 的陈旧窗口自动淘汰。
    pub(super) fn snapshot(&self, logged_in: bool) -> Vec<QuotaBucket> {
        self.snapshot_with_timestamp(logged_in).0
    }
}

pub(super) async fn probe_claude_quota(
    cache: &ClaudeQuotaCache,
    init_cache: &ClaudeInitCache,
) -> ProviderQuotaSnapshot {
    let Ok(bin) = find_claude_bin() else {
        init_cache.clear();
        cache.clear();
        return logged_out_quota();
    };
    let deadline = tokio::time::Instant::now() + QUOTA_TOTAL_TIMEOUT;
    let auth_probe = run_short(&bin, &["auth", "status", "--json"], STATUS_TIMEOUT).await;
    let snapshot = apply_auth_probe(
        cache,
        auth_probe
            .as_ref()
            .ok()
            .map(|out| (out.success, out.stdout.as_str())),
    );
    if snapshot.confirmed_logged_out {
        init_cache.clear();
        cache.clear();
        return snapshot;
    }
    if !snapshot.logged_in {
        return snapshot;
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let probe = if !remaining.is_zero() {
        run_lightweight_probe(&bin, remaining).await.ok()
    } else {
        None
    };
    finalize_quota_after_probe(snapshot, cache, init_cache, probe)
}

/// 合并轻量探针结果与进程内流式额度缓存：
/// 探针未确认时，若缓存仍有未过期桶与真实 `updated_at`，保留桶并回填真实 `updated_at`（绝不伪造 `now`）；
/// 仅当最终无有效桶时才标 `transient_failure: true` 交由上层保旧。
fn finalize_quota_after_probe(
    mut snapshot: ProviderQuotaSnapshot,
    cache: &ClaudeQuotaCache,
    init_cache: &ClaudeInitCache,
    probe: Option<ProbeSnapshot>,
) -> ProviderQuotaSnapshot {
    let mut usage_confirmed = false;
    if let Some(snap) = probe {
        if init_cache.record_account(snap.account.as_ref()) {
            cache.clear();
        }
        if snap.usage_ok {
            cache.set_overage_name(snap.overage_name);
            cache.record_buckets(snap.usage_buckets);
            usage_confirmed = true;
        } else if snap.usage_confirmed_unavailable {
            usage_confirmed = true;
        }
        if snapshot.plan_label.is_none() {
            snapshot.plan_label = snap.account.and_then(|a| a.subscription_type);
        }
    }
    let (buckets, updated_at) = cache.snapshot_with_timestamp(true);
    snapshot.buckets = buckets;
    if !usage_confirmed {
        if let Some(ts) = updated_at.filter(|_| !snapshot.buckets.is_empty()) {
            snapshot.checked_at = Some(ts);
            snapshot.transient_failure = false;
        } else {
            snapshot.transient_failure = true;
            snapshot.checked_at = None;
        }
    }
    snapshot
}

fn apply_auth_probe(
    cache: &ClaudeQuotaCache,
    auth_probe: Option<(bool, &str)>,
) -> ProviderQuotaSnapshot {
    let (logged_in, plan_label, clear_on_logout) = match auth_probe {
        Some((success, stdout)) => match parse_auth_status(stdout) {
            Some((true, plan)) if success => (true, plan, false),
            // 只要 JSON 明确声明 `loggedIn: false`（不依赖退出码）即视为已登出并清空缓存。
            Some((false, _)) => (false, None, true),
            // JSON 解析失败或退出异常时绝不误清有效缓存。
            Some((true, _)) | None => (false, None, false),
        },
        // 探测超时或瞬态失败时不清空已缓存的官方限额窗口。
        None => (false, None, false),
    };
    if clear_on_logout {
        let _ = cache.snapshot(false);
        return logged_out_quota();
    }
    if !logged_in {
        return transient_quota_failure();
    }
    ProviderQuotaSnapshot {
        logged_in: true,
        plan_label,
        buckets: cache.snapshot(true),
        checked_at: Some(now_epoch_ms()),
        stale: None,
        transient_failure: false,
        confirmed_logged_out: false,
    }
}

pub(super) fn parse_auth_status(raw: &str) -> Option<(bool, Option<String>)> {
    let val = serde_json::from_str::<Value>(raw.trim()).ok()?;
    let logged_in = val.get("loggedIn").and_then(Value::as_bool)?;
    if !logged_in {
        return Some((false, None));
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
    Some((true, plan))
}

#[cfg(test)]
pub(super) fn parse_claude_rate_limits(msg: &Value) -> Vec<QuotaBucket> {
    parse_claude_rate_limits_with_overage(msg, None)
}

pub(super) fn parse_claude_rate_limits_with_overage(
    msg: &Value,
    overage_name: Option<&str>,
) -> Vec<QuotaBucket> {
    let mut buckets = Vec::new();
    // 形态 1：`{ "rate_limits": { "five_hour": {...}, "seven_day": {...}, ... } }`
    if let Some(rl) = msg.get("rate_limits").filter(|v| v.is_object()) {
        for &(id, scope, mins, label) in CLAUDE_WINDOW_META {
            if let Some(win) = rl.get(id)
                && let Some(bucket) = parse_window(id, scope, Some(mins), label, win)
            {
                buckets.push(bucket);
            }
        }
    }
    // 形态 2：`{ "type": "rate_limit_event", "rate_limit_info": { "rateLimitType": "five_hour", "utilization": 0.42, "resetsAt": ... } }`
    if buckets.is_empty()
        && let Some(info) = msg.get("rate_limit_info").filter(|v| v.is_object())
    {
        let raw_type = info
            .get("rateLimitType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if raw_type == "seven_day_overage_included"
            && let Some(name) = overage_name.map(str::trim).filter(|s| !s.is_empty())
        {
            let (id, scope) = scoped_seven_day_bucket_meta(name);
            if let Some(bucket) = parse_window(&id, &scope, Some(10_080), name, info) {
                buckets.push(bucket);
            }
            return buckets;
        }
        let (id, scope, mins, label) = CLAUDE_WINDOW_META
            .iter()
            .copied()
            .find(|(key, ..)| *key == raw_type)
            .map(|(key, sc, m, lb)| (key, sc, Some(m), lb))
            .unwrap_or_else(|| {
                let fallback_id = if raw_type.is_empty() {
                    "rate_window"
                } else {
                    raw_type
                };
                (fallback_id, "global", None, "速率窗口")
            });
        if let Some(bucket) = parse_window(id, scope, mins, label, info) {
            buckets.push(bucket);
        }
    }
    buckets
}

fn parse_window(
    id: &str,
    scope: &str,
    window_duration_mins: Option<u64>,
    label: &str,
    win: &Value,
) -> Option<QuotaBucket> {
    let used_pct = if let Some(pct) = parse_valid_utilization(win.get("used_percentage")) {
        pct
    } else {
        let util = parse_valid_utilization(win.get("utilization"))?;
        if util <= 1.0 { util * 100.0 } else { util }
    };
    let remaining_percent = Some(used_to_remaining(used_pct));
    let resets_at = win
        .get("resets_at")
        .or_else(|| win.get("resetsAt"))
        .and_then(Value::as_i64)
        .map(normalize_epoch_ms);
    Some(quota_bucket(
        id,
        scope,
        window_duration_mins,
        label,
        remaining_percent,
        resets_at,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_auth_status_and_stream_rate_limits() {
        let (logged_in, plan) = parse_auth_status(
            r#"{"loggedIn":true,"authMethod":"oauth_token","configDirectory":"/tmp/.claude"}"#,
        )
        .expect("有效登录 JSON");
        assert!(logged_in);
        assert_eq!(plan.as_deref(), Some("Claude 订阅"));
        assert_eq!(
            parse_auth_status(r#"{"loggedIn":false}"#),
            Some((false, None))
        );
        assert_eq!(parse_auth_status("not json"), None);
        assert_eq!(parse_auth_status(r#"{"authMethod":"oauth_token"}"#), None);

        let buckets = parse_claude_rate_limits(&json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": 1738425600 },
                "seven_day": { "used_percentage": 41.2, "resets_at": 1738857600 }
            }
        }));
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].id.as_deref(), Some("five_hour"));
        assert_eq!(buckets[0].scope.as_deref(), Some("global"));
        assert_eq!(buckets[0].window_duration_mins, Some(300));
        assert_eq!(buckets[0].label, "5 小时");
        assert_eq!(buckets[0].remaining_percent, Some(77));
        assert_eq!(buckets[0].resets_at, Some(1_738_425_600_000));
        assert_eq!(buckets[1].id.as_deref(), Some("seven_day"));
        assert_eq!(buckets[1].window_duration_mins, Some(10_080));
        assert_eq!(buckets[1].remaining_percent, Some(59));
    }

    #[test]
    fn auth_probe_clears_cache_only_on_explicit_logout_and_keeps_model_buckets() {
        let future_sec = chrono::Utc::now().timestamp() + 3600;
        let cache = ClaudeQuotaCache::default();
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "rateLimitType": "seven_day", "utilization": 0.2, "resetsAt": future_sec }
        }));
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "rateLimitType": "seven_day_sonnet", "utilization": 0.4, "resetsAt": future_sec }
        }));
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "rateLimitType": "seven_day_opus", "utilization": 0.7, "resetsAt": future_sec }
        }));

        // JSON 解析失败绝不误清有效缓存，并向注册表上报瞬态失败。
        let malformed = apply_auth_probe(&cache, Some((true, "warning: updating cli")));
        assert!(!malformed.logged_in);
        assert!(malformed.transient_failure);
        assert!(!malformed.confirmed_logged_out);
        assert!(malformed.buckets.is_empty());

        let logged = apply_auth_probe(
            &cache,
            Some((true, r#"{"loggedIn":true,"subscriptionType":"Max"}"#)),
        );
        assert!(logged.logged_in);
        assert_eq!(logged.plan_label.as_deref(), Some("Max"));
        let labels: Vec<(&str, Option<&str>, Option<u8>)> = logged
            .buckets
            .iter()
            .map(|b| (b.label.as_str(), b.scope.as_deref(), b.remaining_percent))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("7 天", Some("global"), Some(80)),
                ("7 天 (Sonnet)", Some("sonnet"), Some(60)),
                ("7 天 (Opus)", Some("opus"), Some(30)),
            ]
        );

        // 即使命令返回非零退出码，只要 JSON 明确声明 loggedIn: false，必须清空缓存。
        let logged_out = apply_auth_probe(&cache, Some((false, r#"{"loggedIn":false}"#)));
        assert!(!logged_out.logged_in);
        assert!(logged_out.confirmed_logged_out);
        assert!(!logged_out.transient_failure);
        assert!(logged_out.buckets.is_empty());
        assert!(cache.snapshot(true).is_empty());
    }

    #[test]
    fn overage_slug_deduplicates_with_get_usage_and_clears_on_none() {
        let future_sec = chrono::Utc::now().timestamp() + 3600;
        let cache = ClaudeQuotaCache::default();
        cache.set_overage_name(Some("Sonnet 4.5 (Beta)".into()));
        let (usage_buckets, overage) = crate::claude::usage::parse_get_usage_response(&json!({
            "subtype": "success",
            "response": {
                "rate_limits": {
                    "model_scoped": [
                        { "display_name": "Sonnet 4.5 (Beta)", "utilization": 20.0, "resets_at": future_sec }
                    ]
                }
            }
        }));
        assert_eq!(overage.as_deref(), Some("Sonnet 4.5 (Beta)"));
        cache.record_buckets(usage_buckets);
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "seven_day_overage_included",
                "utilization": 0.4,
                "resetsAt": future_sec
            }
        }));
        let buckets = cache.snapshot(true);
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].id.as_deref(), Some("seven_day_sonnet_4_5_beta"));
        assert_eq!(buckets[0].remaining_percent, Some(60));

        // 传入 None 必须清空旧 overage_name。
        cache.set_overage_name(None);
        let after_clear = parse_claude_rate_limits_with_overage(
            &json!({
                "type": "rate_limit_event",
                "rate_limit_info": { "rateLimitType": "seven_day_overage_included", "utilization": 0.5 }
            }),
            cache
                .overage_name
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .as_deref(),
        );
        assert_eq!(
            after_clear[0].id.as_deref(),
            Some("seven_day_overage_included")
        );
    }

    #[test]
    fn probe_failure_without_fresh_buckets_returns_transient_failure_and_filters_invalid_util() {
        let cache = ClaudeQuotaCache::default();
        let init_cache = ClaudeInitCache::default();
        let base = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("Pro".into()),
            buckets: Vec::new(),
            checked_at: Some(12345),
            stale: None,
            transient_failure: false,
            confirmed_logged_out: false,
        };

        // 轻探针失败且无进程内新鲜桶 -> 必须返回 transient_failure: true 保旧磁盘缓存。
        let failed = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
        assert!(failed.transient_failure);
        assert!(failed.checked_at.is_none());

        // 轻探针失败但进程内有未过期的实时流额度桶 -> 保留桶并回填真实 `updated_at`（不伪造 `base.checked_at`），且保持非瞬态失败。
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "five_hour",
                "utilization": 0.25,
                "resetsAt": (now_epoch_ms() / 1000) + 3600
            }
        }));
        {
            cache.state.lock().expect("state").updated_at = Some(77_777);
        }
        let fallback_stream = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
        assert_eq!(fallback_stream.buckets.len(), 1);
        assert!(!fallback_stream.transient_failure);
        assert_eq!(fallback_stream.checked_at, Some(77_777));
        assert!(fallback_stream.logged_in);

        // 缓存桶全部过期后探针仍失败 -> 退回 transient_failure: true 且 checked_at 为 None。
        cache.clear();
        cache.record_msg(&json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "rateLimitType": "five_hour",
                "utilization": 0.25,
                "resetsAt": (now_epoch_ms() / 1000) - 60
            }
        }));
        let expired = finalize_quota_after_probe(base.clone(), &cache, &init_cache, None);
        assert!(expired.buckets.is_empty());
        assert!(expired.transient_failure);
        assert!(expired.checked_at.is_none());
        cache.clear();

        // `get_usage` 明确返回 `rate_limits_available: false` -> 非瞬态失败。
        let confirmed_none = finalize_quota_after_probe(
            base,
            &cache,
            &init_cache,
            Some(ProbeSnapshot {
                version: None,
                models: Vec::new(),
                account: None,
                usage_buckets: Vec::new(),
                overage_name: None,
                usage_ok: false,
                usage_confirmed_unavailable: true,
            }),
        );
        assert!(!confirmed_none.transient_failure);
        assert!(confirmed_none.buckets.is_empty());

        // 负数利用率必须被过滤，不产生脏桶。
        let invalid = parse_claude_rate_limits(&json!({
            "rate_limits": {
                "five_hour": { "used_percentage": -5.0 },
                "seven_day": { "utilization": -0.2 }
            }
        }));
        assert!(invalid.is_empty());
    }
}
