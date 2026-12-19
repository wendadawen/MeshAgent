//! Antigravity (`agy`) 官方额度探测：完全基于 `agy usage --json` 原生结构化输出。

use std::future::Future;
use std::time::{Duration, Instant};

use chrono::DateTime;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::agy::find_agy_bin;
use crate::process::run_short;
use crate::quota::{
    fraction_to_remaining, logged_out_quota, now_epoch_ms, quota_bucket, slugify,
    transient_quota_failure,
};
use crate::traits::ProviderQuotaSnapshot;

/// 内层超时严格小于 `ProviderRegistry::QUOTA_PROBE_TIMEOUT`（12s），避免外层强杀截断回收。
pub(super) const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const QUOTA_THROTTLE_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct QuotaCacheInner {
    /// 仅在 `clear()` 时递增，隔离跨强制刷新的旧额度回写。
    clear_epoch: u64,
    /// 每次发起真实探测时递增。
    fetch_epoch: u64,
    /// 当前缓存态对应的发起代号；瞬态失败不推进，避免吞掉并发的明确登出。
    last_epoch: u64,
    last: Option<(Instant, ProviderQuotaSnapshot)>,
}

/// 实例级额度节流缓存（挂在 `AgyAdapter` 上，零全局静态态；严禁缓存失败或未登录态）。
#[derive(Default)]
pub(super) struct AgyQuotaCache {
    inner: Mutex<QuotaCacheInner>,
}

impl AgyQuotaCache {
    /// 清空额度节流缓存（供强制刷新穿透）。
    pub(super) async fn clear(&self) {
        let mut guard = self.inner.lock().await;
        guard.clear_epoch = guard.clear_epoch.wrapping_add(1);
        guard.last = None;
        guard.last_epoch = 0;
    }

    async fn get_or_fetch_with_clock<C, F, Fut>(&self, now_fn: C, fetch: F) -> ProviderQuotaSnapshot
    where
        C: Fn() -> Instant,
        F: FnOnce() -> Fut,
        Fut: Future<Output = ProviderQuotaSnapshot>,
    {
        let before = now_fn();
        let (clear_epoch, my_epoch) = {
            let mut guard = self.inner.lock().await;
            if let Some((fetched_at, snap)) = guard.last.as_ref()
                && before.saturating_duration_since(*fetched_at) < QUOTA_THROTTLE_TTL
            {
                return snap.clone();
            }
            guard.fetch_epoch = guard.fetch_epoch.wrapping_add(1);
            (guard.clear_epoch, guard.fetch_epoch)
        };
        let fresh = fetch().await;
        let finished_at = now_fn();
        let mut guard = self.inner.lock().await;
        if guard.clear_epoch != clear_epoch || my_epoch < guard.last_epoch {
            return fresh;
        }
        if fresh.confirmed_logged_out {
            guard.last = None;
            guard.last_epoch = my_epoch;
        } else if fresh.logged_in && !fresh.transient_failure {
            guard.last = Some((finished_at, fresh.clone()));
            guard.last_epoch = my_epoch;
        }
        fresh
    }

    #[cfg(test)]
    async fn get_or_fetch_with<F, Fut>(&self, now: Instant, fetch: F) -> ProviderQuotaSnapshot
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ProviderQuotaSnapshot>,
    {
        self.get_or_fetch_with_clock(|| now, fetch).await
    }
}

pub(super) async fn probe_agy_quota(cache: &AgyQuotaCache) -> ProviderQuotaSnapshot {
    cache
        .get_or_fetch_with_clock(Instant::now, fetch_agy_quota)
        .await
}

async fn fetch_agy_quota() -> ProviderQuotaSnapshot {
    let Some(bin) = find_agy_bin() else {
        return logged_out_quota();
    };
    let Ok(out) = run_short(&bin, &["usage", "--json"], QUOTA_TIMEOUT).await else {
        return transient_quota_failure();
    };
    if !out.success {
        let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
        if combined.contains("not logged in") || combined.contains("unauthenticated") {
            return logged_out_quota();
        }
        return transient_quota_failure();
    }
    parse_agy_usage_json(&out.stdout).unwrap_or_else(transient_quota_failure)
}

pub(super) fn parse_agy_usage_json(raw: &str) -> Option<ProviderQuotaSnapshot> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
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
            let bucket_id = if scope == "global" {
                window_key.to_owned()
            } else {
                format!("{scope}_{window_key}")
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
                    .map(fraction_to_remaining)
            };
            // 未触碰过的额度桶会上报 Unix Epoch（<= 0），置空避免前端显示 1970 年重置时间。
            let resets_at = item
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis())
                .filter(|&ms| ms > 0);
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

fn normalize_window(
    window: Option<&str>,
    name: Option<&str>,
) -> (&'static str, Option<u64>, &'static str) {
    match window.unwrap_or("").to_ascii_lowercase().as_str() {
        "5h" => ("5h", Some(300), "5 小时"),
        "weekly" | "7d" => ("7d", Some(10_080), "7 天"),
        _ => {
            let n = name.unwrap_or("").to_ascii_lowercase();
            if n.contains("five") || n.contains("5") {
                ("5h", Some(300), "5 小时")
            } else if n.contains("week") {
                ("7d", Some(10_080), "7 天")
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
    async fn clear_during_inflight_fetch_discards_stale_quota_writeback() {
        let cache = std::sync::Arc::new(AgyQuotaCache::default());
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());

        let task = tokio::spawn({
            let cache = std::sync::Arc::clone(&cache);
            let started = std::sync::Arc::clone(&started);
            let release = std::sync::Arc::clone(&release);
            async move {
                cache
                    .get_or_fetch_with_clock(Instant::now, move || async move {
                        started.notify_one();
                        release.notified().await;
                        ProviderQuotaSnapshot {
                            logged_in: true,
                            plan_label: Some("stale-after-clear".into()),
                            ..Default::default()
                        }
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("fetch 启动");
        cache.clear().await;
        release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("fetch 完成")
            .expect("无 panic");
        assert!(
            cache.inner.lock().await.last.is_none(),
            "clear() 之前的旧额度结果不得回写缓存"
        );
    }

    #[tokio::test]
    async fn concurrent_fetches_bump_epoch_so_older_result_cannot_overwrite_newer_quota() {
        let cache = std::sync::Arc::new(AgyQuotaCache::default());
        let a_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let a_release = std::sync::Arc::new(tokio::sync::Notify::new());

        let task_a = tokio::spawn({
            let cache = std::sync::Arc::clone(&cache);
            let a_started = std::sync::Arc::clone(&a_started);
            let a_release = std::sync::Arc::clone(&a_release);
            async move {
                cache
                    .get_or_fetch_with_clock(Instant::now, move || async move {
                        a_started.notify_one();
                        a_release.notified().await;
                        ProviderQuotaSnapshot {
                            logged_in: true,
                            plan_label: Some("stale-a".into()),
                            ..Default::default()
                        }
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), a_started.notified())
            .await
            .expect("A 启动");

        let b = cache
            .get_or_fetch_with_clock(Instant::now, || async {
                ProviderQuotaSnapshot {
                    logged_in: true,
                    plan_label: Some("fresh-b".into()),
                    ..Default::default()
                }
            })
            .await;
        assert_eq!(b.plan_label.as_deref(), Some("fresh-b"));

        a_release.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("A 完成")
            .expect("无 panic");
        assert_eq!(
            cache
                .inner
                .lock()
                .await
                .last
                .as_ref()
                .and_then(|(_, s)| s.plan_label.as_deref()),
            Some("fresh-b")
        );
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
            cache.inner.lock().await.last.is_none(),
            "并发瞬态失败不得吞掉明确的 confirmed_logged_out"
        );
    }
}
