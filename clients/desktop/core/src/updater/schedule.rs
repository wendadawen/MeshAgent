//! 桌面端更新后台定时检查、启动期安装记录恢复、预约空闲自动安装与旧版内嵌 Hub 空闲自动切新。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_updater::{
    InstallRecordOutcome, UpdateStateDto, evaluate_install_record_in_dir, now_unix_ms,
};
use tokio::sync::watch;

use super::{InstallOptions, UpdaterManager};

const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(12);
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
const RESUME_MIN_GAP_SECS: u64 = 30 * 60;
const OUTDATED_HUB_BOOT_GRACE: Duration = Duration::from_secs(4);
const OUTDATED_HUB_POLL_FAST: Duration = Duration::from_secs(3);
const OUTDATED_HUB_POLL_IDLE: Duration = Duration::from_secs(15);
/// 旧版内嵌 Hub 必须连续空闲达到该时长才自动重启切新，避免撞上用户刚读完回复准备追问的瞬间。
const OUTDATED_HUB_IDLE_HOLD: Duration = Duration::from_secs(10);
const DEFERRED_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFERRED_IDLE_HOLD: Duration = Duration::from_secs(4);

static LAST_BG_CHECK_SECS: AtomicU64 = AtomicU64::new(0);

fn elapsed_secs_since_boot() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs()
}

pub(super) fn start_background_scheduler(mgr: Arc<UpdaterManager>) {
    tokio::spawn(async move {
        let outcome = evaluate_install_record_in_dir(
            Some(mgr.config.app_data_dir.as_path()),
            &mgr.config.app_version,
            now_unix_ms(),
        )
        .await;
        let resume_hub = outcome.resume_local_hub();
        if let InstallRecordOutcome::Suppressed { message, .. } = outcome {
            mgr.publish(UpdateStateDto::Error {
                current: mgr.config.app_version.clone(),
                message,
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
    // 启动初期已有定时检查任务，跳过首屏获焦触发，避免与冷启动竞态抢锁。
    if now < STARTUP_CHECK_DELAY.as_secs() {
        return;
    }
    let prev = LAST_BG_CHECK_SECS.load(Ordering::Relaxed);
    if prev > 0 && now.saturating_sub(prev) < RESUME_MIN_GAP_SECS {
        return;
    }
    let mgr = Arc::clone(mgr);
    tokio::spawn(async move {
        run_background_tick(&mgr).await;
    });
}

async fn run_background_tick(mgr: &UpdaterManager) {
    if mgr.check_and_prefetch_background().await {
        LAST_BG_CHECK_SECS.store(elapsed_secs_since_boot(), Ordering::Relaxed);
    }
}

/// 监听热更新后仍在跑任务的旧版内嵌 Hub：任务全部归零并连续空闲满 `OUTDATED_HUB_IDLE_HOLD` 后自动平滑切到新版 Hub。
async fn watch_outdated_embedded_hub(mgr: Arc<UpdaterManager>) {
    tokio::time::sleep(OUTDATED_HUB_BOOT_GRACE).await;
    let mut idle_since: Option<Instant> = None;
    loop {
        let summary = mgr.local_hub.runtime_summary().await;
        if !summary.is_outdated_embedded(&mgr.config.app_version) {
            idle_since = None;
            tokio::time::sleep(OUTDATED_HUB_POLL_IDLE).await;
            continue;
        }
        if summary.active_work() > 0 {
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
                        tracing::info!(
                            version = %mgr.config.app_version,
                            "旧版内嵌 Hub 已在空闲时自动平滑升级为新版"
                        );
                    }
                    Ok(false) => {
                        idle_since = None;
                    }
                    Err(err) => {
                        idle_since = None;
                        tracing::warn!("空闲自动切换新版内嵌 Hub 失败，稍后重试: {err}");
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

/// 预约「空闲后自动安装」守护：持续监测本机 Hub 活跃任务数并刷新横幅计数，归零稳定后自动触发安装重启。
pub(super) fn spawn_deferred_install_watcher(
    mgr: Arc<UpdaterManager>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut last_work: Option<usize> = None;
        let mut idle_since: Option<Instant> = None;
        loop {
            tokio::select! {
                biased;
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(DEFERRED_POLL_INTERVAL) => {}
            }
            if *cancel_rx.borrow() {
                return;
            }
            let summary = mgr.local_hub.runtime_summary().await;
            let active_work = if summary.running {
                summary.active_work()
            } else {
                0
            };
            if active_work > 0 {
                idle_since = None;
                if last_work != Some(active_work) {
                    last_work = Some(active_work);
                    let version = mgr
                        .core
                        .with_pending(|p| p.map(|item| item.release.version.clone()));
                    if let Some(version) = version {
                        mgr.publish(UpdateStateDto::WaitingIdle {
                            current: mgr.config.app_version.clone(),
                            version,
                            active_work,
                        });
                    } else {
                        return;
                    }
                }
                continue;
            }
            let started = *idle_since.get_or_insert_with(Instant::now);
            if started.elapsed() >= DEFERRED_IDLE_HOLD {
                if *cancel_rx.borrow() {
                    return;
                }
                if let Err(err) = mgr.install_manual(InstallOptions::default()).await {
                    tracing::warn!(detail = %err.detail, "预约空闲自动安装失败");
                }
                return;
            }
        }
    });
}
