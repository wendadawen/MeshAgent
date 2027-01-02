//! 桌面端更新后台定时检查、启动期安装记录恢复、预约空闲自动安装与旧版内嵌 Hub 空闲自动切新。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_protocol::ErrorCode;
use mesh_updater::{
    InstallRecordOutcome, UpdateErrorReason, UpdateKind, UpdateStateDto, UpdateTarget,
    evaluate_install_record_in_dir, now_unix_ms,
};
use tokio::sync::watch;

use crate::local_hub::LocalHubRuntimeSummary;

use super::{BgCheckOutcome, InstallOptions, UpdaterManager};

/// 预约「空闲后自动安装」的代际与取消通道状态。
#[derive(Default)]
pub(super) struct DeferredSlot {
    generation: u64,
    cancel_tx: Option<watch::Sender<bool>>,
}

impl UpdaterManager {
    /// 取消已预约的「空闲后自动安装」：加代际握手且仅在仍处 `WaitingIdle` 时恢复状态，
    /// 绝不取消或覆盖已进入 `Downloading` / `Installing` 的流程。
    pub fn cancel_deferred_install(&self) {
        let was_active = {
            let Ok(mut slot) = self.deferred.lock() else {
                return;
            };
            if let Some(tx) = slot.cancel_tx.take() {
                slot.generation = slot.generation.wrapping_add(1);
                let _ = tx.send(true);
                true
            } else {
                false
            }
        };
        if !was_active {
            return;
        }
        let current = self.effective_version();
        let next = self.restored_pending_state(&current);
        let _ = self.publish_if(
            |cur| matches!(cur, Some(UpdateStateDto::WaitingIdle { .. })),
            next,
        );
    }

    pub(super) fn has_active_deferred_watcher(&self) -> bool {
        self.deferred
            .lock()
            .ok()
            .is_some_and(|slot| slot.cancel_tx.is_some())
    }

    pub(super) fn is_deferred_active(&self, generation: u64) -> bool {
        self.deferred
            .lock()
            .ok()
            .is_some_and(|slot| slot.generation == generation && slot.cancel_tx.is_some())
    }

    pub(super) fn arm_deferred_watcher(&self) -> (u64, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        let mut generation = 1;
        if let Ok(mut slot) = self.deferred.lock() {
            if let Some(old) = slot.cancel_tx.take() {
                let _ = old.send(true);
            }
            slot.generation = slot.generation.wrapping_add(1);
            generation = slot.generation;
            slot.cancel_tx = Some(tx);
        }
        (generation, rx)
    }

    pub(super) fn clear_deferred_watcher(&self) {
        if let Ok(mut slot) = self.deferred.lock() {
            slot.generation = slot.generation.wrapping_add(1);
            if let Some(tx) = slot.cancel_tx.take() {
                let _ = tx.send(true);
            }
        }
    }

    /// 守望者获取操作锁后原子认领本代预约；若期间已被取消或替换，返回 `false` 立即中止。
    pub(super) fn take_deferred_for_install(&self, generation: u64) -> bool {
        let Ok(mut slot) = self.deferred.lock() else {
            return false;
        };
        if slot.generation != generation || slot.cancel_tx.is_none() {
            return false;
        }
        slot.generation = slot.generation.wrapping_add(1);
        slot.cancel_tx.take();
        true
    }

    /// 守望者因 `RateLimited` 退出时同步离开 `WaitingIdle`，避免前端永久卡死。
    pub(super) fn abort_deferred_if_active(&self, generation: u64, message: String) {
        let matched = {
            let Ok(mut slot) = self.deferred.lock() else {
                return;
            };
            if slot.generation != generation || slot.cancel_tx.is_none() {
                return;
            }
            slot.generation = slot.generation.wrapping_add(1);
            if let Some(tx) = slot.cancel_tx.take() {
                let _ = tx.send(true);
            }
            true
        };
        if matched {
            let target = self
                .core
                .with_pending(|p| p.map(|item| item.release.target()));
            let _ = self.publish_if(
                |cur| matches!(cur, Some(UpdateStateDto::WaitingIdle { .. })),
                UpdateStateDto::Error {
                    current: self.effective_version(),
                    message,
                    reason: UpdateErrorReason::Install,
                    target,
                },
            );
        }
    }
}

const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(12);
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
const RESUME_MIN_GAP_SECS: u64 = 30 * 60;
const OUTDATED_HUB_BOOT_GRACE: Duration = Duration::from_secs(4);
const OUTDATED_HUB_POLL_FAST: Duration = Duration::from_secs(3);
const OUTDATED_HUB_POLL_IDLE: Duration = Duration::from_secs(60);
/// 旧版内嵌 Hub 必须连续空闲达到该时长才自动重启切新，避免撞上用户刚读完回复准备追问的瞬间。
const OUTDATED_HUB_IDLE_HOLD: Duration = Duration::from_secs(10);
const OUTDATED_HUB_MAX_RESTARTS: u8 = 2;
const DEFERRED_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFERRED_IDLE_HOLD: Duration = Duration::from_secs(4);

#[derive(Default)]
struct OutdatedRestartGuard {
    last_pair: Option<(String, String)>,
    attempts: u8,
    tripped: bool,
}

impl OutdatedRestartGuard {
    fn allow(&mut self, old_version: &str, target_version: &str) -> bool {
        let same_pair = self
            .last_pair
            .as_ref()
            .is_some_and(|(old, target)| old == old_version && target == target_version);
        if !same_pair {
            self.last_pair = Some((old_version.to_owned(), target_version.to_owned()));
            self.attempts = 0;
            self.tripped = false;
        }
        !self.tripped && self.attempts < OUTDATED_HUB_MAX_RESTARTS
    }

    fn record_attempt(&mut self, old_version: &str, target_version: &str) -> bool {
        let _ = self.allow(old_version, target_version);
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts >= OUTDATED_HUB_MAX_RESTARTS {
            self.tripped = true;
            return true;
        }
        false
    }

    fn observe_summary(&mut self, summary: &LocalHubRuntimeSummary, target_version: &str) {
        // 仅在确认 Hub 在线且不再落后（已升级或已切为外部 Hub；未知版本内嵌 Hub 不得清零熔断）时复位。
        if summary.state == crate::local_hub::HubState::Running
            && !summary.is_outdated_embedded(target_version)
            && (!summary.embedded || summary.version.is_some())
        {
            self.reset();
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

static LAST_BG_CHECK_SECS: AtomicU64 = AtomicU64::new(0);
static BG_CHECK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn elapsed_secs_since_boot() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs()
}

pub(super) fn should_trigger_resume_check(
    now: u64,
    last: u64,
    startup_delay: u64,
    min_gap: u64,
) -> bool {
    if now < startup_delay {
        return false;
    }
    last == 0 || now.saturating_sub(last) >= min_gap
}

/// 评估预约自动安装的权威活跃负载：返回 `Some(count)` 表示仍忙或活跃状态未知（严禁自动重启），
/// 返回 `None` 表示 Hub 已停止或已读取到匹配 PID 且任务归零。
pub(super) fn eval_deferred_poll(
    summary: &LocalHubRuntimeSummary,
    opts: InstallOptions,
) -> Option<usize> {
    if summary.state == crate::local_hub::HubState::Stopped {
        return None;
    }
    if !summary.activity_known {
        return Some(opts.local_sessions_busy.max(1));
    }
    let busy = summary.active_work();
    (busy > 0).then_some(busy)
}

pub(super) fn start_background_scheduler(mgr: Arc<UpdaterManager>) {
    tokio::spawn(async move {
        mgr.spawn_ui_bundle_cleanup();
        let outcome = evaluate_install_record_in_dir(
            Some(mgr.config.app_data_dir.as_path()),
            &mgr.config.app_version,
            now_unix_ms(),
        )
        .await;
        let resume_hub = outcome.resume_local_hub();
        if let InstallRecordOutcome::Suppressed {
            record, message, ..
        } = outcome
        {
            mgr.publish(UpdateStateDto::Error {
                current: mgr.config.app_version.clone(),
                message,
                reason: UpdateErrorReason::NotApplied,
                // 安装记录只有整包更新会写。
                target: Some(UpdateTarget {
                    version: record.target_version,
                    protocol_version: None,
                    update_kind: UpdateKind::Native,
                }),
            });
        }
        if resume_hub {
            let hub = Arc::clone(&mgr.local_hub);
            tokio::spawn(async move {
                if let Err(err) = hub.start().await {
                    tracing::warn!("更新重启后恢复内嵌 Hub 失败: {err}");
                }
            });
        }

        // 启动旧版内嵌 Hub 空闲自动切新守卫（仅作用于热更新后遗留的旧版内嵌 Hub，绝不干扰正在运行的任务）。
        tokio::spawn(watch_outdated_embedded_hub(Arc::clone(&mgr)));

        tokio::time::sleep(STARTUP_CHECK_DELAY).await;
        run_background_tick(&mgr).await;
        let mut interval = tokio::time::interval(PERIODIC_CHECK_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            run_background_tick(&mgr).await;
        }
    });
}

pub(super) fn notify_window_resumed(mgr: &Arc<UpdaterManager>) {
    let now = elapsed_secs_since_boot();
    let prev = LAST_BG_CHECK_SECS.load(Ordering::Relaxed);
    if !should_trigger_resume_check(
        now,
        prev,
        STARTUP_CHECK_DELAY.as_secs(),
        RESUME_MIN_GAP_SECS,
    ) {
        return;
    }
    if BG_CHECK_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let mgr = Arc::clone(mgr);
    tokio::spawn(async move {
        struct ResetInFlight;
        impl Drop for ResetInFlight {
            fn drop(&mut self) {
                BG_CHECK_IN_FLIGHT.store(false, Ordering::Release);
            }
        }
        let _reset = ResetInFlight;
        run_background_tick(&mgr).await;
    });
}

pub(super) fn record_bg_check_timestamp(outcome: BgCheckOutcome, now_secs: u64) {
    if outcome == BgCheckOutcome::Ran {
        // 用 `.max(1)` 区分「从未检查（0）」与「刚完成检查」。
        LAST_BG_CHECK_SECS.store(now_secs.max(1), Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(super) fn last_bg_check_secs() -> u64 {
    LAST_BG_CHECK_SECS.load(Ordering::Relaxed)
}

async fn run_background_tick(mgr: &Arc<UpdaterManager>) {
    let outcome = mgr.check_and_prefetch_background().await;
    record_bg_check_timestamp(outcome, elapsed_secs_since_boot());
}

/// 监听热更新后仍在跑任务的旧版内嵌 Hub：仅在权威活跃快照确认归零且连续空闲满 `OUTDATED_HUB_IDLE_HOLD` 后切新；
/// 若重启后版本号仍未推进或连续失败达上限即熔断，待目标应用版本变化后自动复位。
async fn watch_outdated_embedded_hub(mgr: Arc<UpdaterManager>) {
    tokio::time::sleep(OUTDATED_HUB_BOOT_GRACE).await;
    let mut idle_since: Option<Instant> = None;
    let mut guard = OutdatedRestartGuard::default();
    loop {
        if let Some(_operation) = mgr.core.try_lock_operation()
            && let Err(err) = mgr.local_hub.resume_interrupted_switch().await
        {
            tracing::warn!(%err, "恢复中断的内嵌 Hub 切换失败");
        }
        let summary = mgr.local_hub.runtime_summary().await;
        guard.observe_summary(&summary, &mgr.config.app_version);
        if !summary.is_outdated_embedded(&mgr.config.app_version) {
            idle_since = None;
            tokio::time::sleep(OUTDATED_HUB_POLL_IDLE).await;
            continue;
        }
        let old_ver = summary.version.as_deref().unwrap_or("");
        if !guard.allow(old_ver, &mgr.config.app_version) {
            idle_since = None;
            tokio::time::sleep(OUTDATED_HUB_POLL_IDLE).await;
            continue;
        }
        if !summary.is_idle_confirmed() {
            idle_since = None;
            tokio::time::sleep(OUTDATED_HUB_POLL_FAST).await;
            continue;
        }
        let started = *idle_since.get_or_insert_with(Instant::now);
        if started.elapsed() >= OUTDATED_HUB_IDLE_HOLD {
            if let Some(_op_guard) = mgr.core.try_lock_operation() {
                match mgr
                    .local_hub
                    .restart_outdated_embedded_if_idle(&mgr.config.app_version)
                    .await
                {
                    Ok(true) => {
                        idle_since = None;
                        if guard.record_attempt(old_ver, &mgr.config.app_version) {
                            tracing::warn!(
                                old_version = %old_ver,
                                target_version = %mgr.config.app_version,
                                "旧版内嵌 Hub 多次自动切新后版本仍未推进，已熔断停止自动重启"
                            );
                        } else {
                            tracing::info!(
                                version = %mgr.config.app_version,
                                "旧版内嵌 Hub 已在空闲时自动平滑升级为新版"
                            );
                        }
                    }
                    Ok(false) => {
                        idle_since = None;
                    }
                    Err(err) => {
                        idle_since = None;
                        let tripped = guard.record_attempt(old_ver, &mgr.config.app_version);
                        if tripped {
                            tracing::warn!(
                                old_version = %old_ver,
                                target_version = %mgr.config.app_version,
                                "旧版内嵌 Hub 自动切换连续失败达上限，已熔断停止自动重启: {err}"
                            );
                        } else {
                            tracing::warn!("空闲自动切换新版内嵌 Hub 失败，稍后重试: {err}");
                        }
                        tokio::time::sleep(OUTDATED_HUB_POLL_IDLE).await;
                        continue;
                    }
                }
            } else {
                idle_since = None;
            }
        }
        tokio::time::sleep(OUTDATED_HUB_POLL_FAST).await;
    }
}

/// 预约「空闲后自动安装」守护：持续核验权威活跃负载（未知则保守视为忙碌，不自动杀进程），
/// 任务归零稳定后携代际握手与原始 `opts` 触发安装重启。
pub(super) fn spawn_deferred_install_watcher(
    mgr: Arc<UpdaterManager>,
    generation: u64,
    mut cancel_rx: watch::Receiver<bool>,
    opts: InstallOptions,
) {
    tokio::spawn(async move {
        let mut last_work: Option<usize> = None;
        let mut idle_since: Option<Instant> = None;
        loop {
            tokio::select! {
                biased;
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() || !mgr.is_deferred_active(generation) {
                        return;
                    }
                }
                _ = tokio::time::sleep(DEFERRED_POLL_INTERVAL) => {}
            }
            if *cancel_rx.borrow() || !mgr.is_deferred_active(generation) {
                return;
            }
            let summary = mgr.local_hub.runtime_summary().await;
            if let Some(active_work) = eval_deferred_poll(&summary, opts) {
                idle_since = None;
                if last_work != Some(active_work) {
                    last_work = Some(active_work);
                    let version = mgr
                        .core
                        .with_pending(|p| p.map(|item| item.release.version().to_owned()));
                    if let Some(version) = version {
                        if mgr.is_deferred_active(generation) {
                            let _ = mgr.publish_if(
                                |cur| matches!(cur, Some(UpdateStateDto::WaitingIdle { .. })),
                                UpdateStateDto::WaitingIdle {
                                    current: mgr.effective_version(),
                                    version,
                                    active_work,
                                },
                            );
                        } else {
                            return;
                        }
                    } else {
                        return;
                    }
                }
                continue;
            }
            let started = *idle_since.get_or_insert_with(Instant::now);
            if started.elapsed() >= DEFERRED_IDLE_HOLD {
                if *cancel_rx.borrow() || !mgr.is_deferred_active(generation) {
                    return;
                }
                if let Err(err) = mgr.install_from_watcher(generation, opts).await {
                    tracing::warn!(detail = %err.detail, "预约空闲自动安装失败");
                    if err.code == ErrorCode::RateLimited {
                        mgr.abort_deferred_if_active(generation, err.detail);
                    }
                }
                return;
            }
        }
    });
}

#[cfg(test)]
mod outdated_guard_tests {
    use super::{LocalHubRuntimeSummary, OutdatedRestartGuard};

    #[test]
    fn outdated_restart_guard_trips_after_cap_and_resets_on_new_target() {
        let mut g = OutdatedRestartGuard::default();
        assert!(g.allow("0.10.4", "0.10.5"));
        assert!(!g.record_attempt("0.10.4", "0.10.5"));
        assert!(g.allow("0.10.4", "0.10.5"));
        assert!(g.record_attempt("0.10.4", "0.10.5"));
        assert!(!g.allow("0.10.4", "0.10.5"));

        // 瞬时 !summary.running 或未知版本的内嵌 Hub 绝不得清零已熔断计数。
        g.observe_summary(&LocalHubRuntimeSummary::default(), "0.10.5");
        assert!(!g.allow("0.10.4", "0.10.5"));
        let unknown_ver = LocalHubRuntimeSummary {
            state: crate::local_hub::HubState::Running,
            embedded: true,
            version: None,
            ..Default::default()
        };
        g.observe_summary(&unknown_ver, "0.10.5");
        assert!(!g.allow("0.10.4", "0.10.5"));

        // 确认在线且已升级或已切为外部 Hub 时才复位熔断。
        let upgraded = LocalHubRuntimeSummary {
            state: crate::local_hub::HubState::Running,
            embedded: true,
            version: Some("0.10.5".into()),
            ..Default::default()
        };
        g.observe_summary(&upgraded, "0.10.5");
        assert!(g.allow("0.10.4", "0.10.5"));

        // 应用版本变化后应自动复位熔断。
        assert!(!g.record_attempt("0.10.4", "0.10.5"));
        assert!(g.record_attempt("0.10.4", "0.10.5"));
        assert!(!g.allow("0.10.4", "0.10.5"));
        assert!(g.allow("0.10.4", "0.10.6"));
    }
}
