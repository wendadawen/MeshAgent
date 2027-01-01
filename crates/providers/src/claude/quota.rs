//! Claude Code 官方登录态与会话流实时限额探测：
//! - 登录态来自官方 `claude auth status --json`（不触碰钥匙串与未公开内部接口）；
//! - 5 小时 / 7 天官方限额窗口来自 Claude Code 对话流中原生上报的 `rate_limits` / `rate_limit_event`。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use mesh_protocol::QuotaBucket;
use serde_json::Value;

use crate::claude::find_claude_bin;
use crate::claude::gateway_usage::{
    GATEWAY_USAGE_TIMEOUT, GatewayUsageOutcome, probe_gateway_usage, resolve_custom_gateway_config,
};
use crate::claude::probe::{ClaudeInitCache, ProbeSnapshot, run_lightweight_probe};
use crate::claude::usage::{
    CLAUDE_WINDOW_META, parse_reset_timestamp, parse_valid_utilization,
    scoped_seven_day_bucket_meta,
};
use crate::process::run_short;
use crate::quota::{
    logged_out_quota, now_epoch_ms, quota_bucket, transient_quota_failure, used_to_remaining_opt,
};
use crate::traits::ProviderQuotaSnapshot;

/// 严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s）：状态检查 3s + 轻量探针余量共 <= 10s。
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const QUOTA_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// 流式限额缓存新鲜窗：与注册表探测周期一致（60s），超时回退保留 `stale: Some(true)` 不覆写磁盘新快照。
const STREAM_FRESH_WINDOW_MS: i64 = 60_000;

struct CachedBucket {
    bucket: QuotaBucket,
    updated_at: i64,
}

#[derive(Default)]
struct CachedQuotaState {
    buckets: Vec<CachedBucket>,
    overage_name: Option<String>,
}

/// 归属于 `ClaudeDriver` 实例的流式限额缓存（单锁原子维护桶与超额展示名，多实例与单测完全隔离）。
#[derive(Default)]
pub(super) struct ClaudeQuotaCache {
    state: Mutex<CachedQuotaState>,
}

impl ClaudeQuotaCache {
    /// 记录或清空 `get_usage` 探测到的模型超额桶展示名，供流式 `seven_day_overage_included` 对齐同一行。
    #[cfg(test)]
    pub(super) fn set_overage_name(&self, name: Option<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.overage_name = name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        }
    }

    /// 用权威 `get_usage` 控制回包原子替换超额展示名与额度桶快照（清除已下线或不再适用的旧桶）。
    pub(super) fn replace_usage(&self, overage_name: Option<String>, incoming: Vec<QuotaBucket>) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        guard.overage_name = overage_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let now_ms = now_epoch_ms();
        guard.buckets = incoming
            .into_iter()
            .map(|bucket| CachedBucket {
                bucket,
                updated_at: now_ms,
            })
            .collect();
    }

    /// 增量合并会话流式限额事件解析出的结构化额度桶，并按桶记录真实写入时间。
    #[cfg(test)]
    pub(super) fn record_buckets(&self, incoming: Vec<QuotaBucket>) {
        if incoming.is_empty() {
            return;
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        merge_buckets_locked(&mut guard.buckets, incoming);
    }

    /// 清空全部缓存额度桶与模型超额桶名称（明确登出、切账号或切纯 API 密钥时调用）。
    pub(super) fn clear(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.buckets.clear();
            guard.overage_name = None;
        }
    }

    /// 按窗口标签增量合并更新（单锁内读取超额展示名并写桶，避免并发清空/换号竞态）。
    pub(super) fn record_msg_if(&self, msg: &Value, is_current: impl FnOnce() -> bool) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if !is_current() {
            return;
        }
        let incoming = parse_claude_rate_limits_with_overage(msg, guard.overage_name.as_deref());
        if !incoming.is_empty() {
            merge_buckets_locked(&mut guard.buckets, incoming);
        }
    }

    /// 读取有效窗口快照及最旧有效桶的真实更新时间：未登录时清空；超 `resets_at` 或兜底 TTL 自动淘汰。
    pub(super) fn snapshot_with_timestamp(
        &self,
        logged_in: bool,
    ) -> (Vec<QuotaBucket>, Option<i64>) {
        let Ok(mut guard) = self.state.lock() else {
            return (Vec::new(), None);
        };
        if !logged_in {
            guard.buckets.clear();
            guard.overage_name = None;
            return (Vec::new(), None);
        }
        let now_ms = now_epoch_ms();
        guard.buckets.retain(|entry| {
            crate::quota::quota_bucket_valid(
                mesh_protocol::ProviderKind::Claude,
                &entry.bucket,
                entry.updated_at,
                now_ms,
            )
        });
        let oldest = guard.buckets.iter().map(|entry| entry.updated_at).min();
        let buckets = guard
            .buckets
            .iter()
            .map(|entry| entry.bucket.clone())
            .collect();
        (buckets, oldest)
    }
}

fn merge_buckets_locked(target: &mut Vec<CachedBucket>, incoming: Vec<QuotaBucket>) {
    let now_ms = now_epoch_ms();
    for item in incoming {
        if let Some(existing) = target.iter_mut().find(|entry| {
            (item.id.is_some() && entry.bucket.id == item.id)
                || (item.id.is_none() && entry.bucket.label == item.label)
        }) {
            existing.bucket = item;
            existing.updated_at = now_ms;
        } else {
            target.push(CachedBucket {
                bucket: item,
                updated_at: now_ms,
            });
        }
    }
}

/// 将轻量探针快照同步至账号/模型能力缓存与实时额度缓存；返回本次是否已权威确认额度态。
pub(super) fn apply_probe_snapshot(
    cache: &ClaudeQuotaCache,
    init_cache: &ClaudeInitCache,
    snap: &mut ProbeSnapshot,
) -> bool {
    // 先判定账号切换（切号会清空旧映射），再写入本次探测到的新映射（V50-988）。
    if init_cache.record_account(snap.account.as_ref()) {
        cache.clear();
    }
    init_cache.record_model_1m_map(std::mem::take(&mut snap.suffix_1m_map));
    if snap.usage_ok {
        let now_ms = now_epoch_ms();
        let active_buckets: Vec<QuotaBucket> = std::mem::take(&mut snap.usage_buckets)
            .into_iter()
            .filter(|b| b.resets_at.is_none_or(|ts| ts > now_ms))
            .collect();
        // 仅返回已过期桶时不得覆盖旧的有效额度缓存（V50-648）。
        if active_buckets.is_empty() {
            return false;
        }
        cache.replace_usage(snap.overage_name.take(), active_buckets);
        true
    } else if snap.usage_confirmed_unavailable {
        cache.clear();
        true
    } else {
        false
    }
}

/// 解析后的 `claude auth status --json` 摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AuthStatus {
    pub logged_in: bool,
    pub plan_label: Option<String>,
    pub is_api_key: bool,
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
    let config_dir = auth_probe
        .as_ref()
        .ok()
        .and_then(|out| extract_auth_config_dir(&out.stdout));
    let (snapshot, skip_usage_probe) = apply_auth_probe(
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
    if skip_usage_probe {
        return try_probe_custom_gateway(snapshot, cache, config_dir.as_deref(), deadline).await;
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let probe = if !remaining.is_zero() {
        run_lightweight_probe(&bin, remaining).await.ok()
    } else {
        None
    };
    let confirmed_unavailable = probe
        .as_ref()
        .is_some_and(|snap| snap.usage_confirmed_unavailable);
    let snapshot = finalize_quota_after_probe(snapshot, cache, init_cache, probe);
    if confirmed_unavailable {
        return try_probe_custom_gateway(snapshot, cache, config_dir.as_deref(), deadline).await;
    }
    snapshot
}

fn apply_gateway_usage_outcome(
    mut snapshot: ProviderQuotaSnapshot,
    cache: &ClaudeQuotaCache,
    outcome: GatewayUsageOutcome,
) -> ProviderQuotaSnapshot {
    match outcome {
        GatewayUsageOutcome::Buckets(buckets) => {
            cache.replace_usage(None, buckets.clone());
            snapshot.buckets = buckets;
            snapshot.checked_at = Some(now_epoch_ms());
            snapshot.transient_failure = false;
            snapshot.stale = None;
            if matches!(
                snapshot.plan_label.as_deref(),
                None | Some("Claude 订阅") | Some("API 密钥")
            ) {
                snapshot.plan_label = Some("API 网关".into());
            }
        }
        GatewayUsageOutcome::Unsupported => {
            cache.clear();
        }
        GatewayUsageOutcome::TransientError => {
            snapshot.transient_failure = true;
            snapshot.checked_at = None;
        }
    }
    snapshot
}

async fn try_probe_custom_gateway(
    snapshot: ProviderQuotaSnapshot,
    cache: &ClaudeQuotaCache,
    config_dir: Option<&Path>,
    deadline: tokio::time::Instant,
) -> ProviderQuotaSnapshot {
    let Some(gw_cfg) = resolve_custom_gateway_config(config_dir) else {
        return snapshot;
    };
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let timeout = remaining.min(GATEWAY_USAGE_TIMEOUT);
    let outcome = probe_gateway_usage(&gw_cfg, timeout).await;
    apply_gateway_usage_outcome(snapshot, cache, outcome)
}

fn extract_auth_config_dir(raw: &str) -> Option<PathBuf> {
    let cleaned = crate::process::strip_noise(raw);
    let val = crate::json_util::find_json_object(&cleaned, |v| {
        v.get("loggedIn").is_some_and(Value::is_boolean)
    })?;
    val.get("configDirectory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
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
    if let Some(mut snap) = probe {
        usage_confirmed = apply_probe_snapshot(cache, init_cache, &mut snap);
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
            snapshot.stale =
                (now_epoch_ms().saturating_sub(ts) > STREAM_FRESH_WINDOW_MS).then_some(true);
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
) -> (ProviderQuotaSnapshot, bool) {
    let parsed = match auth_probe {
        Some((success, stdout)) => match parse_auth_status(stdout) {
            Some(status) if status.logged_in && success => Some(status),
            // 只要 JSON 明确声明 `loggedIn: false`（不依赖退出码）即视为已登出并清空缓存。
            Some(status) if !status.logged_in => {
                cache.clear();
                return (logged_out_quota(), true);
            }
            // JSON 解析失败或退出异常时绝不误清有效缓存。
            _ => None,
        },
        // 探测超时或瞬态失败时不清空已缓存的官方限额窗口。
        None => None,
    };
    let Some(status) = parsed else {
        return (transient_quota_failure(), true);
    };
    if status.is_api_key {
        cache.clear();
        return (
            ProviderQuotaSnapshot {
                logged_in: true,
                plan_label: status.plan_label.or_else(|| Some("API 密钥".into())),
                buckets: Vec::new(),
                checked_at: Some(now_epoch_ms()),
                stale: None,
                transient_failure: false,
                confirmed_logged_out: false,
            },
            true,
        );
    }
    (
        ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: status.plan_label,
            buckets: cache.snapshot_with_timestamp(true).0,
            checked_at: Some(now_epoch_ms()),
            stale: None,
            transient_failure: false,
            confirmed_logged_out: false,
        },
        false,
    )
}

pub(super) fn parse_auth_status(raw: &str) -> Option<AuthStatus> {
    let cleaned = crate::process::strip_noise(raw);
    let val = crate::json_util::find_json_object(&cleaned, |v| {
        v.get("loggedIn").is_some_and(Value::is_boolean)
    })?;
    let logged_in = val.get("loggedIn").and_then(Value::as_bool)?;
    if !logged_in {
        return Some(AuthStatus {
            logged_in: false,
            plan_label: None,
            is_api_key: false,
        });
    }
    let auth_method = val
        .get("authMethod")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_api_key =
        auth_method.eq_ignore_ascii_case("api_key") || auth_method.eq_ignore_ascii_case("apiKey");
    let plan_label = val
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if auth_method.eq_ignore_ascii_case("oauth_token") {
                Some("Claude 订阅".into())
            } else if is_api_key {
                Some("API 密钥".into())
            } else {
                None
            }
        });
    Some(AuthStatus {
        logged_in: true,
        plan_label,
        is_api_key,
    })
}

#[derive(Clone, Copy)]
enum UtilizationScale {
    /// `0..=100` 百分比量纲（如 `rate_limits` 对象）。
    Percent,
    /// `0.0..=1.0+` 比例量纲（如 `rate_limit_event.rate_limit_info`，超额 `1.01` 表示 `101%` 已用）。
    Ratio,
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
                && let Some(bucket) =
                    parse_window(id, scope, Some(mins), label, win, UtilizationScale::Percent)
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
            if let Some(bucket) = parse_window(
                &id,
                &scope,
                Some(10_080),
                name,
                info,
                UtilizationScale::Ratio,
            ) {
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
        if let Some(bucket) = parse_window(id, scope, mins, label, info, UtilizationScale::Ratio) {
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
    scale: UtilizationScale,
) -> Option<QuotaBucket> {
    let used_pct = if let Some(pct) = parse_valid_utilization(win.get("used_percentage")) {
        pct
    } else {
        let util = parse_valid_utilization(win.get("utilization"))?;
        match scale {
            UtilizationScale::Percent => util,
            UtilizationScale::Ratio => {
                let pct = util * 100.0;
                if !pct.is_finite() {
                    return None;
                }
                pct
            }
        }
    };
    let remaining_percent = Some(used_to_remaining_opt(used_pct)?);
    let resets_at = parse_reset_timestamp(win.get("resets_at").or_else(|| win.get("resetsAt")));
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
#[path = "quota_tests.rs"]
mod tests;
