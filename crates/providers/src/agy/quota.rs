//! Antigravity (`agy`) 官方额度探测：完全基于 `agy usage --json` 原生结构化输出。

use std::future::Future;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::agy::epoch_cache::{CacheAction, EpochTtlCache};
use crate::agy::find_agy_bin;
use crate::json_util::find_json_object;
use crate::process::run_short;
use crate::quota::{
    FIVE_HOUR_MINS, SEVEN_DAY_MINS, fraction_to_remaining_opt, logged_out_quota, now_epoch_ms,
    parse_reset_timestamp, quota_bucket, slugify, transient_quota_failure,
};
use crate::traits::ProviderQuotaSnapshot;

/// 内层超时严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s），避免外层强杀截断回收。
pub(super) const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const QUOTA_THROTTLE_TTL: Duration = Duration::from_secs(60);

fn classify_quota(fresh: &ProviderQuotaSnapshot) -> CacheAction<ProviderQuotaSnapshot> {
    if fresh.confirmed_logged_out {
        CacheAction::Evict
    } else if fresh.logged_in && !fresh.transient_failure {
        CacheAction::Store(fresh.clone())
    } else {
        // 瞬态失败不推进已提交代号，避免吞掉并发明确登出。
        CacheAction::Ignore {
            advance_epoch: false,
        }
    }
}

/// 实例级额度节流缓存（挂在 `AgyAdapter` 上，零全局静态态；严禁缓存失败或未登录态）。
pub(super) struct AgyQuotaCache {
    inner: EpochTtlCache<(), ProviderQuotaSnapshot>,
}

impl Default for AgyQuotaCache {
    fn default() -> Self {
        Self {
            inner: EpochTtlCache::new(QUOTA_THROTTLE_TTL, None),
        }
    }
}

impl AgyQuotaCache {
    /// 清空额度节流缓存（供强制刷新穿透）。
    pub(super) async fn clear(&self) {
        self.inner.clear().await;
    }

    async fn get_or_fetch_with_clock<C, F, Fut>(&self, now_fn: C, fetch: F) -> ProviderQuotaSnapshot
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Fut,
        Fut: Future<Output = ProviderQuotaSnapshot>,
    {
        self.inner
            .get_or_fetch_with_clock(&(), now_fn, fetch, classify_quota)
            .await
    }

    #[cfg(test)]
    async fn get_or_fetch_with<F, Fut>(&self, now: Instant, fetch: F) -> ProviderQuotaSnapshot
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ProviderQuotaSnapshot>,
    {
        self.inner
            .get_or_fetch_with(&(), now, fetch, classify_quota)
            .await
    }
}

pub(super) async fn probe_agy_quota(cache: &AgyQuotaCache) -> ProviderQuotaSnapshot {
    cache
        .get_or_fetch_with_clock(Instant::now, fetch_agy_quota)
        .await
}

fn is_agy_logged_out_error(stdout: &str, stderr: &str) -> bool {
    let combined = crate::process::strip_noise(&format!("{stdout}\n{stderr}")).to_ascii_lowercase();
    combined.contains("not logged in") || combined.contains("unauthenticated")
}

async fn fetch_agy_quota() -> ProviderQuotaSnapshot {
    let Some(bin) = find_agy_bin() else {
        return logged_out_quota();
    };
    let Ok(out) = run_short(&bin, &["usage", "--json"], QUOTA_TIMEOUT).await else {
        return transient_quota_failure();
    };
    if !out.success {
        if is_agy_logged_out_error(&out.stdout, &out.stderr) {
            return logged_out_quota();
        }
        return transient_quota_failure();
    }
    parse_agy_usage_json(&out.stdout).unwrap_or_else(transient_quota_failure)
}

fn extract_agy_json_value(cleaned: &str) -> Option<Value> {
    let trimmed = cleaned.trim();
    let is_usage_payload = |val: &Value| {
        let status = val.get("status").and_then(Value::as_str).unwrap_or("");
        status.eq_ignore_ascii_case("UNAUTHENTICATED")
            || (status.eq_ignore_ascii_case("SUCCESS")
                && val
                    .pointer("/command/data/groups")
                    .is_some_and(Value::is_array))
    };
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && val.is_object()
        && is_usage_payload(&val)
    {
        return Some(val);
    }
    // 使用 O(N) 单遍括号匹配提取真正的 usage 载荷，跳过前置 banner（如 `{"status":"ok"}`），
    // 同时杜绝重复 `{` 触发 O(N²) CPU DoS。
    if let Some(found) = find_json_object(trimmed, is_usage_payload) {
        return Some(found);
    }
    find_json_object(trimmed, |val| val.get("status").is_some())
}

pub(super) fn parse_agy_usage_json(raw: &str) -> Option<ProviderQuotaSnapshot> {
    let cleaned = crate::process::strip_noise(raw);
    let val = extract_agy_json_value(&cleaned)?;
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
    let mut id_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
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
            let base_id = if scope == "global" {
                window_key.to_owned()
            } else {
                format!("{scope}_{window_key}")
            };
            let count = id_counts.entry(base_id.clone()).or_insert(0);
            *count += 1;
            let bucket_id = if *count == 1 {
                base_id
            } else {
                format!("{base_id}_{count}")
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
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .and_then(fraction_to_remaining_opt)
            };
            // 未触碰过的额度桶会上报 Unix Epoch（<= 0），由公共解析器过滤避免前端显示 1970 年重置时间。
            let resets_at = parse_reset_timestamp(item.get("reset_time"));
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
    // 空 groups / 空 buckets 视作瞬态异常，防止空快照覆盖抹除注册表有效额度缓存。
    if buckets.is_empty() {
        return None;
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
            let slug = slugify(trimmed);
            let scope = if slug.is_empty() {
                "global".into()
            } else {
                slug
            };
            (scope, trimmed.to_owned())
        }
    }
}

fn contains_token_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nbytes = needle.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + nbytes.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        from = end;
    }
    false
}

fn normalize_window(
    window: Option<&str>,
    name: Option<&str>,
) -> (&'static str, Option<u64>, &'static str) {
    match window.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "5h" => ("5h", Some(FIVE_HOUR_MINS), "5 小时"),
        "weekly" | "7d" => ("7d", Some(SEVEN_DAY_MINS), "7 天"),
        _ => {
            let n = name.unwrap_or("").trim().to_ascii_lowercase();
            // 先匹配周窗并要求词边界，避免 "GPT-5 Weekly" 或 "15h quota" 误归为 5 小时。
            if n.contains("week") || contains_token_word(&n, "7d") {
                ("7d", Some(SEVEN_DAY_MINS), "7 天")
            } else if n.contains("five")
                || contains_token_word(&n, "5h")
                || contains_token_word(&n, "5 hour")
                || contains_token_word(&n, "5-hour")
            {
                ("5h", Some(FIVE_HOUR_MINS), "5 小时")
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

    #[test]
    fn filters_epoch_and_negative_reset_times() {
        let sample = r#"{
          "status": "SUCCESS",
          "command": {
            "data": {
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    { "window": "5h", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z" },
                    { "window": "weekly", "remaining_fraction": 0.9, "reset_time": "1969-12-31T23:59:59Z" },
                    { "window": "5h", "remaining_fraction": 0.5, "reset_time": "2026-12-13T03:34:41Z" }
                  ]
                }
              ]
            }
          }
        }"#;
        let snap = parse_agy_usage_json(sample).expect("parse usage");
        assert_eq!(snap.buckets.len(), 3);
        assert_eq!(snap.buckets[0].resets_at, None);
        assert_eq!(snap.buckets[1].resets_at, None);
        assert!(snap.buckets[2].resets_at.is_some());
    }

    #[tokio::test]
    async fn throttles_valid_quota_and_never_caches_failures_or_logout() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = AgyQuotaCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();

        let make_snap = |label: &str| ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some(label.into()),
            ..Default::default()
        };

        // 瞬态失败绝不写入缓存。
        let transient = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0, || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    transient_quota_failure()
                })
                .await
        };
        assert!(transient.transient_failure);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 确认未登录绝不写入缓存。
        let logged_out = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0 + Duration::from_secs(1), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    logged_out_quota()
                })
                .await
        };
        assert!(logged_out.confirmed_logged_out);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 有效快照写入缓存并在 TTL 内命中。
        let first = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0 + Duration::from_secs(2), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    make_snap("first")
                })
                .await
        };
        assert_eq!(first.plan_label.as_deref(), Some("first"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let second = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0 + Duration::from_secs(61), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    make_snap("second")
                })
                .await
        };
        assert_eq!(second.plan_label.as_deref(), Some("first"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // TTL 到期后若明确登出，清空旧缓存且后续调用继续重探。
        let out_after_ttl = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0 + Duration::from_secs(62), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    logged_out_quota()
                })
                .await
        };
        assert!(out_after_ttl.confirmed_logged_out);
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        let third = {
            let calls = Arc::clone(&calls);
            cache
                .get_or_fetch_with(t0 + Duration::from_secs(63), || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    make_snap("third")
                })
                .await
        };
        assert_eq!(third.plan_label.as_deref(), Some("third"));
        assert_eq!(calls.load(Ordering::SeqCst), 5);

        // 验证节流时间戳取自 fetch 完成后，且 clear() 立即穿透节流缓存。
        let clock = Arc::new(std::sync::Mutex::new(t0 + Duration::from_secs(200)));
        let c1 = Arc::clone(&clock);
        let c2 = Arc::clone(&clock);
        let _ = cache
            .get_or_fetch_with_clock(
                move || *c1.lock().unwrap(),
                move || async move {
                    *c2.lock().unwrap() = t0 + Duration::from_secs(210);
                    make_snap("after-slow-fetch")
                },
            )
            .await;
        let cached = cache
            .get_or_fetch_with(t0 + Duration::from_secs(265), || async {
                make_snap("should-not-run")
            })
            .await;
        assert_eq!(cached.plan_label.as_deref(), Some("after-slow-fetch"));
        cache.clear().await;
        let bypassed = cache
            .get_or_fetch_with(t0 + Duration::from_secs(266), || async {
                make_snap("fresh-after-clear")
            })
            .await;
        assert_eq!(bypassed.plan_label.as_deref(), Some("fresh-after-clear"));
    }

    #[tokio::test]
    async fn confirmed_logout_not_swallowed_by_concurrent_transient_failure() {
        let cache = std::sync::Arc::new(AgyQuotaCache::default());
        let t0 = Instant::now();
        let _ = cache
            .get_or_fetch_with(t0, || async {
                ProviderQuotaSnapshot {
                    logged_in: true,
                    plan_label: Some("old-login".into()),
                    ..Default::default()
                }
            })
            .await;

        let a_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let a_release = std::sync::Arc::new(tokio::sync::Notify::new());
        let expired = t0 + Duration::from_secs(61);
        let task_a = tokio::spawn({
            let cache = std::sync::Arc::clone(&cache);
            let a_started = std::sync::Arc::clone(&a_started);
            let a_release = std::sync::Arc::clone(&a_release);
            async move {
                cache
                    .get_or_fetch_with(expired, move || async move {
                        a_started.notify_one();
                        a_release.notified().await;
                        logged_out_quota()
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), a_started.notified())
            .await
            .expect("A 启动");
        let b = cache
            .get_or_fetch_with(expired, || async { transient_quota_failure() })
            .await;
        assert!(b.transient_failure);
        a_release.notify_one();
        let a = tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        assert!(a.confirmed_logged_out);
        assert!(
            cache.inner.entry(&()).await.is_none(),
            "并发瞬态失败不得吞掉明确的 confirmed_logged_out"
        );
    }

    #[test]
    fn parses_agy_usage_json_with_bom_ansi_and_surrounding_banner_noise() {
        let noisy = "\u{feff}\x1b[33mWarning: telemetry disabled\x1b[0m\n[agy] fetching quota...\n{\n  \"status\": \"SUCCESS\",\n  \"command\": {\n    \"data\": {\n      \"groups\": [\n        {\n          \"name\": \"Gemini Models\",\n          \"buckets\": [\n            { \"window\": \"5h\", \"remaining_fraction\": 0.5, \"reset_time\": \"2027-01-01T00:00:00Z\" }\n          ]\n        }\n      ]\n    }\n  }\n}\n\x1b[90mDone.\x1b[0m\n";
        let snap = parse_agy_usage_json(noisy).expect("应清理 BOM/ANSI 并提取 JSON 对象");
        assert!(snap.logged_in);
        assert_eq!(snap.buckets.len(), 1);
        assert_eq!(snap.buckets[0].remaining_percent, Some(50));
    }

    #[test]
    fn rejects_negative_fraction_fixes_gpt5_weekly_window_and_strips_ansi_logout() {
        // BUG-537: ANSI 转义不得阻断登出匹配。
        assert!(is_agy_logged_out_error("", "\x1b[31mNot\x1b[0m logged in"));
        // BUG-539 / BUG-859: 负 remaining_fraction 过滤为 None；"GPT-5 Weekly" 归为 7 天。
        let sample = r#"{
          "status": "SUCCESS",
          "command": {
            "data": {
              "groups": [{
                "name": "Claude and GPT models",
                "buckets": [
                  { "name": "GPT-5 Weekly", "remaining_fraction": -0.5 },
                  { "name": "5-hour window", "remaining_fraction": 0.4 }
                ]
              }]
            }
          }
        }"#;
        let snap = parse_agy_usage_json(sample).expect("parse");
        assert_eq!(snap.buckets[0].window_duration_mins, Some(SEVEN_DAY_MINS));
        assert_eq!(snap.buckets[0].remaining_percent, None);
        assert_eq!(snap.buckets[1].window_duration_mins, Some(FIVE_HOUR_MINS));
        assert_eq!(snap.buckets[1].remaining_percent, Some(40));
    }

    #[test]
    fn v50_629_647_104_105_650_106_agy_quota_guards() {
        // V50-629: 200 KiB 恶意未闭合 { 载荷 O(N) 快速返回 None。
        let payload = "{\"a\":".repeat(40_000);
        let t0 = Instant::now();
        assert!(parse_agy_usage_json(&payload).is_none());
        assert!(t0.elapsed() < Duration::from_millis(500));

        // V50-647: 空 groups 返回 None 触发 transient_failure 保旧。
        assert!(
            parse_agy_usage_json(r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#)
                .is_none()
        );

        // V50-104: 跳过前置 {"status":"ok"} banner 提取真实 usage 载荷。
        let with_banner = r#"{"status":"ok","msg":"boot"}
{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini","buckets":[{"window":" 5h ","remaining_fraction":0.5},{"window":"5h","remaining_fraction":0.6},{"name":"15h quota","remaining_fraction":0.7}]}]}}}"#;
        let snap = parse_agy_usage_json(with_banner).expect("skip banner");
        assert_eq!(snap.buckets.len(), 3);
        // V50-106 + V50-105: " 5h " trim 并去重为 gemini_5h / gemini_5h_2。
        assert_eq!(snap.buckets[0].id.as_deref(), Some("gemini_5h"));
        assert_eq!(snap.buckets[0].window_duration_mins, Some(FIVE_HOUR_MINS));
        assert_eq!(snap.buckets[1].id.as_deref(), Some("gemini_5h_2"));
        // V50-650: "15h quota" 不误判为 5h。
        assert_eq!(snap.buckets[2].window_duration_mins, None);
        assert_eq!(snap.buckets[2].id.as_deref(), Some("gemini_window"));
    }
}
