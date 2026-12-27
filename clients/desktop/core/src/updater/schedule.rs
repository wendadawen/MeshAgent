//! 桌面端更新后台定时检查、唤醒触发与启动期安装记录恢复（含自动恢复更新前运行中的本地 Hub）。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_updater::{
    InstallRecordOutcome, UpdateStateDto, evaluate_install_record_in_dir, now_unix_ms,
};

use super::UpdaterManager;

const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(12);
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
const RESUME_MIN_GAP_SECS: u64 = 30 * 60;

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
