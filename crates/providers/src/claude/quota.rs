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
    CLAUDE_WINDOW_META, parse_reset_timestamp, parse_valid_utilization,
    scoped_seven_day_bucket_meta,
};
use crate::process::run_short;
use crate::quota::{
    logged_out_quota, now_epoch_ms, quota_bucket, transient_quota_failure, used_to_remaining,
};
use crate::traits::ProviderQuotaSnapshot;

/// 严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s）：状态检查 3s + 轻量探针余量共 <= 10s。
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const QUOTA_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// 流式限额缓存新鲜窗：与注册表探测周期一致（60s），超时回退保留 `stale: Some(true)` 不覆写磁盘新快照。
const STREAM_FRESH_WINDOW_MS: i64 = 60_000;
/// 无 `resets_at` 额度桶的兜底最大存活期（5 分钟），避免缺少重置时间的桶永不过期。
const NO_RESET_BUCKET_TTL_MS: i64 = 5 * 60 * 1000;

struct CachedBucket {
    bucket: QuotaBucket,
    updated_at: i64,
}

#[derive(Default)]
struct CachedQuotaState {
    buckets: Vec<CachedBucket>,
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

    /// 用权威 `get_usage` 控制回包全量替换额度桶快照（清除已下线或不再适用的旧桶）。
    pub(super) fn replace_buckets(&self, incoming: Vec<QuotaBucket>) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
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
    pub(super) fn record_buckets(&self, incoming: Vec<QuotaBucket>) {
        if incoming.is_empty() {
            return;
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let now_ms = now_epoch_ms();
        for item in incoming {
            if let Some(existing) = guard.buckets.iter_mut().find(|entry| {
                (item.id.is_some() && entry.bucket.id == item.id)
                    || (item.id.is_none() && entry.bucket.label == item.label)
            }) {
                existing.bucket = item;
                existing.updated_at = now_ms;
            } else {
                guard.buckets.push(CachedBucket {
                    bucket: item,
                    updated_at: now_ms,
                });
            }
        }
    }

    /// 清空全部缓存额度桶与模型超额桶名称（明确登出或切换账号时调用）。
    pub(super) fn clear(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.buckets.clear();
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
            return (Vec::new(), None);
        }
        let now_ms = now_epoch_ms();
        guard.buckets.retain(|entry| match entry.bucket.resets_at {
            Some(ts) => ts > now_ms,
            None => now_ms.saturating_sub(entry.updated_at) < NO_RESET_BUCKET_TTL_MS,
        });
        let oldest = guard.buckets.iter().map(|entry| entry.updated_at).min();
        let buckets = guard
            .buckets
            .iter()
            .map(|entry| entry.bucket.clone())
            .collect();
        (buckets, oldest)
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
        init_cache.record_model_1m_map(snap.suffix_1m_map);
        if init_cache.record_account(snap.account.as_ref()) {
            cache.clear();
        }
        if snap.usage_ok {
            cache.set_overage_name(snap.overage_name);
            cache.replace_buckets(snap.usage_buckets);
            usage_confirmed = true;
        } else if snap.usage_confirmed_unavailable {
            cache.clear();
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
            UtilizationScale::Ratio => util * 100.0,
        }
    };
    let remaining_percent = Some(used_to_remaining(used_pct));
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
