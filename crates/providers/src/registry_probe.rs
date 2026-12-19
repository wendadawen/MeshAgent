//! 厂商模型与额度探测结果的归并逻辑：维护过期航班丢弃与瞬态失败保旧标 `stale`。

use std::collections::HashMap;
use std::time::Instant;

use mesh_protocol::{ProviderInfo, ProviderKind};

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
            Ok(info) => info,
            Err(_) => {
                let (label, protocol) = driver.display_meta();
                let mut info = crate::session_kit::unavailable_provider_info(kind, label, protocol);
                info.stale = Some(true);
                info
            }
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
                    at: Instant::now(),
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
        // 超时或 CLI 可用但模型列表瞬态为空：有旧缓存则保旧标 `stale`，绝不抹除有效清单。
        transient => {
            if let Some(prev) = cache.get_mut(&kind) {
                prev.disk_warm = false;
                prev.info.stale = Some(true);
                prev.info.checked_at = Some(prev.checked_at);
                return (prev.info.clone(), false);
            }
            let info = match transient {
                Ok(mut info) => {
                    info.stale = None;
                    info.checked_at = Some(now_ms);
                    info
                }
                Err(_) => {
                    let (label, protocol) = driver.display_meta();
                    let mut info =
                        crate::session_kit::unavailable_provider_info(kind, label, protocol);
                    info.stale = Some(true);
                    info
                }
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
    if is_stale {
        let snap = match probed {
            Ok(snap) => snap,
            Err(_) => ProviderQuotaSnapshot {
                stale: Some(true),
                ..ProviderQuotaSnapshot::default()
            },
        };
        return (snap, false);
    }
    match probed {
        Ok(mut snap) if snap.confirmed_logged_out => {
            let had_cache = cache.remove(&kind).is_some();
            snap.logged_in = false;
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
            let checked_at = snap.checked_at.unwrap_or(now_ms);
            snap.checked_at = Some(checked_at);
            snap.stale = None;
            snap.transient_failure = false;
            snap.confirmed_logged_out = false;
            cache.insert(
                kind,
                CachedQuota {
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
