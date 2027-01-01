//! 厂商模型与额度探测结果的归并逻辑：维护过期航班丢弃与瞬态失败保旧标 `stale`。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::watch;

pub(super) type InflightMap<T> =
    Arc<std::sync::Mutex<HashMap<ProviderKind, (u64, watch::Receiver<Option<T>>)>>>;

/// RAII 守卫：确保探测任务退出、取消或 panic 时同步移除对应 `flight_id` 占位，防止永久锁死后续探测。
pub(super) struct InflightGuard<T> {
    pub map: InflightMap<T>,
    pub kind: ProviderKind,
    pub id: u64,
}

impl<T> InflightGuard<T> {
    pub fn clear(&self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.get(&self.kind).is_some_and(|(id, _)| *id == self.id) {
            guard.remove(&self.kind);
        }
    }
}

impl<T> Drop for InflightGuard<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

pub(super) fn strip_checked_at(providers: &[ProviderInfo]) -> Vec<ProviderInfo> {
    providers
        .iter()
        .cloned()
        .map(|mut info| {
            info.checked_at = None;
            info.stale = None;
            info
        })
        .collect()
}

pub(super) async fn wait_flight<T: Clone>(mut rx: watch::Receiver<Option<T>>) -> Option<T> {
    let _ = rx.wait_for(Option::is_some).await;
    rx.borrow().clone()
}

use crate::quota::now_epoch_ms;
use crate::registry_cache::{CachedProbe, CachedQuota};
use crate::traits::{ProviderQuotaSnapshot, SessionDriver};

/// 归并单次模型探测结果。
///
/// 若 `is_stale` 为 `true`（已有更新的探测航班发出），则跳过缓存修改与写盘，仅原样返回结果给旧航班等待者。
pub(super) fn apply_model_probe(
    cache: &mut HashMap<ProviderKind, CachedProbe>,
    kind: ProviderKind,
    driver: &dyn SessionDriver,
    probed: Result<ProviderInfo, tokio::time::error::Elapsed>,
    is_stale: bool,
) -> (ProviderInfo, bool) {
    let now_ms = now_epoch_ms();
    if is_stale {
        let info = match probed {
            Ok(mut info) => {
                if !info.available || info.models.is_empty() {
                    if let Some(prev) = stale_model_from_cache(cache, kind) {
                        return (prev, false);
                    }
                    info.stale = Some(true);
                } else {
                    info.stale = None;
                }
                if info.checked_at.is_none() {
                    info.checked_at = Some(now_ms);
                }
                info
            }
            Err(_) => stale_model_from_cache(cache, kind)
                .unwrap_or_else(|| timeout_unavailable_info(kind, driver)),
        };
        return (info, false);
    }
    match probed {
        Ok(mut info) if info.available && !info.models.is_empty() => {
            info.stale = None;
            info.checked_at = Some(now_ms);
            cache.insert(
                kind,
                CachedProbe {
                    at: Some(Instant::now()),
                    checked_at: now_ms,
                    disk_warm: false,
                    info: info.clone(),
                },
            );
            (info, true)
        }
        // CLI 明确返回不可用（如已卸载或测试主动下线）：清除旧缓存并同步落盘。
        Ok(mut info) if !info.available => {
            let had_cache = cache.remove(&kind).is_some();
            info.stale = None;
            info.checked_at = Some(now_ms);
            (info, had_cache)
        }
        // 超时或 CLI 可用但模型列表瞬态为空：保旧标 `stale` 并清空新鲜时间戳，允许后续探测自愈重试。
        transient => {
            if let Some(prev) = cache.get_mut(&kind) {
                prev.at = None;
                prev.disk_warm = false;
                prev.info.stale = Some(true);
                prev.info.checked_at = Some(prev.checked_at);
                return (prev.info.clone(), false);
            }
            let info = match transient {
                Ok(mut info) => {
                    info.stale = Some(true);
                    info.checked_at = Some(now_ms);
                    info
                }
                Err(_) => timeout_unavailable_info(kind, driver),
            };
            (info, false)
        }
    }
}

/// 归并单次额度探测结果；过期航班不覆写缓存与写盘，瞬态失败保旧标 `stale` 且不伪刷新 `checked_at`。
pub(super) fn apply_quota_probe(
    cache: &mut HashMap<ProviderKind, CachedQuota>,
    kind: ProviderKind,
    probed: Result<ProviderQuotaSnapshot, tokio::time::error::Elapsed>,
    is_stale: bool,
) -> (ProviderQuotaSnapshot, bool) {
    let now_ms = now_epoch_ms();
    if let Some(prev) = cache.get_mut(&kind) {
        prev.prune(kind, now_ms);
    }
    let probed = probed.map(|mut snap| {
        let checked_at = snap.checked_at.unwrap_or(now_ms);
        snap.buckets
            .retain(|bucket| crate::quota::quota_bucket_valid(kind, bucket, checked_at, now_ms));
        snap
    });
    if is_stale {
        let snap = match probed {
            Ok(mut snap) => {
                if snap.transient_failure {
                    if let Some(prev) = stale_quota_from_cache(cache, kind) {
                        return (prev, false);
                    }
                    snap.stale = Some(true);
                } else if snap.confirmed_logged_out {
                    snap.logged_in = false;
                    snap.plan_label = None;
                    snap.buckets.clear();
                    snap.stale = None;
                    snap.checked_at = Some(now_ms);
                } else if snap.checked_at.is_none() {
                    snap.checked_at = Some(now_ms);
                }
                snap.transient_failure = false;
                snap.confirmed_logged_out = false;
                snap
            }
            Err(_) => stale_quota_from_cache(cache, kind).unwrap_or(ProviderQuotaSnapshot {
                stale: Some(true),
                ..ProviderQuotaSnapshot::default()
            }),
        };
        return (snap, false);
    }
    match probed {
        Ok(mut snap) if snap.confirmed_logged_out => {
            let had_cache = cache.remove(&kind).is_some();
            snap.logged_in = false;
            snap.plan_label = None;
            snap.buckets.clear();
            snap.stale = None;
            snap.checked_at = Some(now_ms);
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            (snap, had_cache)
        }
        Ok(snap) if snap.transient_failure => preserve_quota_on_failure(cache, kind),
        Err(_) => preserve_quota_on_failure(cache, kind),
        Ok(mut snap) if snap.logged_in => {
            if snap.stale == Some(true) {
                snap.transient_failure = false;
                snap.confirmed_logged_out = false;
                // 流式回退已超新鲜窗：命中缓存无条件清 `disk_warm`，若回退更新则仅刷新内存不落盘。
                if let Some(prev) = cache.get_mut(&kind) {
                    prev.disk_warm = false;
                    // 磁盘缓存若携带超未来异常时间戳，视为失效不阻断合法流式回退快照更新。
                    let prev_in_future = prev.checked_at > now_ms.saturating_add(5 * 60 * 1000);
                    if !prev_in_future && snap.checked_at.is_none_or(|ts| prev.checked_at >= ts) {
                        let mut out = prev.snapshot.clone();
                        out.stale = Some(true);
                        out.checked_at = Some(prev.checked_at);
                        out.transient_failure = false;
                        out.confirmed_logged_out = false;
                        return (out, false);
                    }
                    if let Some(ts) = snap.checked_at {
                        prev.checked_at = ts;
                        prev.snapshot = snap.clone();
                    }
                }
                return (snap, false);
            }
            let checked_at = snap.checked_at.unwrap_or(now_ms);
            snap.checked_at = Some(checked_at);
            snap.stale = None;
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            cache.insert(
                kind,
                CachedQuota {
                    generation: 0,
                    checked_at,
                    disk_warm: false,
                    snapshot: snap.clone(),
                },
            );
            (snap, true)
        }
        Ok(mut snap) => {
            let had_cache = cache.remove(&kind).is_some();
            snap.stale = None;
            snap.checked_at = Some(now_ms);
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            (snap, had_cache)
        }
    }
}

fn stale_model_from_cache(
    cache: &HashMap<ProviderKind, CachedProbe>,
    kind: ProviderKind,
) -> Option<ProviderInfo> {
    let prev = cache.get(&kind)?;
    let mut out = prev.info.clone();
    out.stale = Some(true);
    out.checked_at = Some(prev.checked_at);
    Some(out)
}

fn timeout_unavailable_info(kind: ProviderKind, driver: &dyn SessionDriver) -> ProviderInfo {
    let (label, protocol) = driver.display_meta();
    let mut info = crate::session_kit::unavailable_provider_info(kind, label, protocol);
    info.stale = Some(true);
    info
}

fn stale_quota_from_cache(
    cache: &HashMap<ProviderKind, CachedQuota>,
    kind: ProviderKind,
) -> Option<ProviderQuotaSnapshot> {
    let prev = cache.get(&kind)?;
    let mut out = prev.snapshot.clone();
    out.stale = Some(true);
    out.checked_at = Some(prev.checked_at);
    out.transient_failure = false;
    out.confirmed_logged_out = false;
    Some(out)
}

fn preserve_quota_on_failure(
    guard: &mut HashMap<ProviderKind, CachedQuota>,
    kind: ProviderKind,
) -> (ProviderQuotaSnapshot, bool) {
    if let Some(prev) = guard.get_mut(&kind) {
        prev.disk_warm = false;
        prev.snapshot.stale = Some(true);
        prev.snapshot.checked_at = Some(prev.checked_at);
        return (prev.snapshot.clone(), false);
    }
    (
        ProviderQuotaSnapshot {
            logged_in: false,
            plan_label: None,
            buckets: Vec::new(),
            checked_at: None,
            stale: Some(true),
            transient_failure: false,
            confirmed_logged_out: false,
        },
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_model_info;
    use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionLaunchSpec};
    use async_trait::async_trait;
    use tokio::sync::mpsc;

    struct StubDriver;

    #[async_trait]
    impl SessionDriver for StubDriver {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Codex
        }
        fn display_meta(&self) -> (&'static str, &'static str) {
            ("Codex", "jsonrpc")
        }
        async fn probe(&self) -> ProviderInfo {
            let mut info =
                crate::session_kit::unavailable_provider_info(ProviderKind::Codex, "Codex", "rpc");
            info.available = true;
            info.version = Some("v-fresh".into());
            info.models = vec![test_model_info("m", "M")];
            info
        }
        async fn open(
            &self,
            _spec: SessionLaunchSpec,
        ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError>
        {
            Err(ProviderError::Unsupported("stub".into()))
        }
    }

    #[tokio::test]
    async fn stale_transient_failures_return_stale_readonly_and_clear_flags() {
        let mut mcache = HashMap::new();
        let driver = StubDriver;
        let fresh_m = driver.probe().await;
        let (_, persist_m) = apply_model_probe(
            &mut mcache,
            ProviderKind::Codex,
            &driver,
            Ok(fresh_m),
            false,
        );
        assert!(persist_m);

        let mut empty_m = driver.probe().await;
        empty_m.models.clear();
        let (stale_m, stale_pm) =
            apply_model_probe(&mut mcache, ProviderKind::Codex, &driver, Ok(empty_m), true);
        assert!(!stale_pm);
        assert_eq!(stale_m.stale, Some(true));
        assert_eq!(stale_m.version.as_deref(), Some("v-fresh"));

        let mut qcache = HashMap::new();
        let fresh_q = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("fresh".into()),
            ..Default::default()
        };
        let (_, persist_q) = apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(fresh_q), false);
        assert!(persist_q);

        // 过期瞬态失败只读返回 stale: Some(true) 且清零内部控制字段，不修改缓存。
        let transient_q = ProviderQuotaSnapshot {
            transient_failure: true,
            confirmed_logged_out: true,
            ..Default::default()
        };
        let (res_t, persist_t) =
            apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(transient_q), true);
        assert!(!persist_t);
        assert_eq!(res_t.stale, Some(true));
        assert_eq!(res_t.plan_label.as_deref(), Some("fresh"));
        assert!(!res_t.transient_failure);
        assert!(!res_t.confirmed_logged_out);
        assert_eq!(
            qcache
                .get(&ProviderKind::Agy)
                .and_then(|e| e.snapshot.stale),
            None
        );

        // 超新鲜窗流式回退不得覆盖更新的磁盘/内存快照或触发落盘，且须同步清 disk_warm。
        if let Some(entry) = qcache.get_mut(&ProviderKind::Agy) {
            entry.disk_warm = true;
        }
        let older_stale_q = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("older-stream".into()),
            checked_at: Some(100),
            stale: Some(true),
            ..Default::default()
        };
        let (res_old, persist_old) =
            apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(older_stale_q), false);
        assert!(!persist_old);
        assert_eq!(res_old.stale, Some(true));
        assert_eq!(res_old.plan_label.as_deref(), Some("fresh"));
        assert!(
            !qcache.get(&ProviderKind::Agy).expect("entry").disk_warm,
            "命中更新缓存返回旧值时必须同步清除 disk_warm"
        );

        // 回退快照比旧 disk_warm 缓存更新时，无条件清 disk_warm 并仅刷新内存、不落盘。
        if let Some(entry) = qcache.get_mut(&ProviderKind::Agy) {
            entry.disk_warm = true;
            entry.checked_at = 100;
        }
        let newer_stale_q = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("newer-stream".into()),
            checked_at: Some(200),
            stale: Some(true),
            ..Default::default()
        };
        let (res_new, persist_new) =
            apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(newer_stale_q), false);
        assert!(!persist_new);
        assert_eq!(res_new.plan_label.as_deref(), Some("newer-stream"));
        let updated = qcache.get(&ProviderKind::Agy).expect("entry");
        assert!(!updated.disk_warm);
        assert_eq!(updated.checked_at, 200);
        assert_eq!(updated.snapshot.plan_label.as_deref(), Some("newer-stream"));

        // 过期成功航班须补填 checked_at；过期明确登出须清理登录态与桶且不改动缓存。
        let stale_ok_m = driver.probe().await;
        let (res_stale_m, persist_sm) = apply_model_probe(
            &mut mcache,
            ProviderKind::Codex,
            &driver,
            Ok(stale_ok_m),
            true,
        );
        assert!(!persist_sm);
        assert!(res_stale_m.checked_at.is_some());
        assert_eq!(res_stale_m.stale, None);

        let stale_out_q = ProviderQuotaSnapshot {
            logged_in: true,
            plan_label: Some("dirty".into()),
            confirmed_logged_out: true,
            ..Default::default()
        };
        let (res_out, persist_out) =
            apply_quota_probe(&mut qcache, ProviderKind::Agy, Ok(stale_out_q), true);
        assert!(!persist_out);
        assert!(!res_out.logged_in);
        assert!(res_out.plan_label.is_none());
        assert!(res_out.buckets.is_empty());
        assert!(res_out.checked_at.is_some());
        assert!(!res_out.confirmed_logged_out);
        assert!(qcache.contains_key(&ProviderKind::Agy));
    }
}
