//! 桌面端后台静默更新调度：启动期核对安装记录、异步恢复内嵌 Hub、每小时轮询、窗口恢复节流与静默预下载落盘。
//!
//! 后台静默任务支持被用户手动检查/安装即时抢占取消并配合有界等锁，绝不因后台任务收尾竞态误拒用户操作；
//! 更新重启后恢复内嵌同机 Hub 改走后台异步任务，避免阻塞主线程导致主窗口假死。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mesh_updater::{
    InstallRecord, InstallRecordOutcome, ProbeOutcome, UpdateStateDto,
    evaluate_install_record_in_dir, format_suppressed_message, is_version_suppressed,
    load_install_record_in_dir, now_unix_ms, system_proxy_url,
};
use tauri::{AppHandle, Manager};
use tokio::sync::{Notify, watch};

use super::cache::{
    cache_downloaded_bytes, check_install_location_writable, cleanup_stale_update_cache,
};
use super::{
    PendingUpdate, UpdaterState, check_sources, configured_endpoints, download_update_bytes,
    is_configured, publish,
};
use crate::commands::DesktopState;
use crate::tauri_shared::{
    MANUAL_UPDATE_LOCK_TIMEOUT, app_version, load_update_config, update_cache_dir,
};

/// 桌面端启动后延迟多久执行首次后台静默检查（避开首屏渲染与连接初始化峰值）。
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(15);

/// 后台静默检查周期（1 小时）。
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// 窗口重新聚焦/休眠唤醒触发检查的最小节流间隔（15 分钟）。
const RESUME_THROTTLE_MS: u64 = 15 * 60 * 1000;

/// 抢占后台静默任务等待其释放锁的最长超时。
const PREEMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 后台调度器共享状态句柄（节流完全依赖单调时钟 `Instant`，免疫 NTP 墙钟回调冻结）。
pub(crate) struct SchedulerHandle {
    started_at: Instant,
    /// 存储「距离 `started_at` 的毫秒数 + 1」，`0` 表示尚未完成过检查。
    last_check_token: AtomicU64,
    resume_notify: Notify,
    silent_active: AtomicBool,
    silent_done: Notify,
    cancel_tx: watch::Sender<u64>,
}

impl SchedulerHandle {
    fn new(started_at: Instant) -> Self {
        let (cancel_tx, _) = watch::channel(0_u64);
        Self {
            started_at,
            last_check_token: AtomicU64::new(0),
            resume_notify: Notify::new(),
            silent_active: AtomicBool::new(false),
            silent_done: Notify::new(),
            cancel_tx,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn record_checked(&self) {
        let token = self.elapsed_ms().saturating_add(1);
        self.last_check_token.store(token, Ordering::Relaxed);
    }

    fn has_checked(&self) -> bool {
        self.last_check_token.load(Ordering::Relaxed) != 0
    }

    fn subscribe_cancel(&self) -> watch::Receiver<u64> {
        self.cancel_tx.subscribe()
    }

    /// 抢占当前正在执行的后台静默检查/预下载，并等待其释放操作锁。
    async fn preempt_silent(&self) {
        self.cancel_tx
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        if !self.silent_active.load(Ordering::Acquire) {
            return;
        }
        let notified = self.silent_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.silent_active.load(Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(PREEMPT_WAIT_TIMEOUT, notified).await;
    }
}

/// 保证操作锁先于 `silent_done` 通知释放的守卫。
struct SilentActiveGuard<'a, G> {
    op_guard: Option<G>,
    handle: &'a SchedulerHandle,
}

impl<G> Drop for SilentActiveGuard<'_, G> {
    fn drop(&mut self) {
        let _ = self.op_guard.take();
        self.handle.silent_active.store(false, Ordering::Release);
        self.handle.silent_done.notify_waiters();
    }
}

/// 静默检查后的动作决策（纯函数，便于单测直接覆盖所有状态转换与防循环分支）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SilentAction {
    /// 无需动作（无新版本或同版本已预下载就绪）。
    Noop,
    /// 命中 `install_record` 防循环抑制，跳过预下载并提示用户手动处理。
    Suppress { message: String },
    /// 静默预下载并落盘至 `Ready` 态。
    Prefetch,
}

/// 根据当前安装记录、是否已预下载就绪与发现的远端版本决定后台动作。
pub(crate) fn decide_silent_action(
    record: Option<&InstallRecord>,
    current_version: &str,
    remote_version: &str,
    already_ready_for_remote: bool,
    now_ms: u64,
) -> SilentAction {
    if let Some(rec) = record
        && is_version_suppressed(rec, current_version, remote_version, now_ms)
    {
        return SilentAction::Suppress {
            message: format_suppressed_message(remote_version),
        };
    }
    if already_ready_for_remote {
        return SilentAction::Noop;
    }
    SilentAction::Prefetch
}

/// 判断窗口恢复/唤醒事件是否应该触发一次节流后的后台检查（入参均为单调相对毫秒）。
pub(crate) fn should_trigger_resume(elapsed_ms: u64, last_check_token: u64) -> bool {
    let min_delay_ms = u64::try_from(INITIAL_CHECK_DELAY.as_millis()).unwrap_or(15_000);
    if elapsed_ms < min_delay_ms {
        return false;
    }
    if last_check_token == 0 {
        return true;
    }
    let last_elapsed_ms = last_check_token - 1;
    elapsed_ms.saturating_sub(last_elapsed_ms) >= RESUME_THROTTLE_MS
}

/// 在桌面端 `setup()` 阶段同步核对启动期 `install_record`、异步恢复内嵌 Hub、清理旧缓存并启动后台静默更新调度。
pub fn start_background_scheduler(app: AppHandle) {
    let handle = Arc::new(SchedulerHandle::new(Instant::now()));
    app.manage(Arc::clone(&handle));

    // 仅同步核对本地 JSON 安装记录，消除首屏拉取状态的竞态闪烁；
    // 若记录要求重启后恢复内嵌同机 Hub，必须异步拉起，彻底消除主窗口启动假死 15~17 秒的问题。
    let resume_local_hub = tauri::async_runtime::block_on(inspect_install_record_on_startup(&app));
    if resume_local_hub {
        let hub_app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(desktop) = hub_app.try_state::<DesktopState>()
                && let Err(err) = desktop.local_hub.start().await
            {
                tracing::warn!(error = %err, "更新重启后自动恢复内嵌同机 Hub 失败");
            }
        });
    }
    cleanup_stale_update_cache(&app);

    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_CHECK_DELAY).await;
        // 若冷启动期间前端已手动检查成功，跳过 15 秒重复检查。
        if !handle.has_checked() {
            run_silent_check_and_prefetch(&app, &handle).await;
        }

        let mut interval = tokio::time::interval(PERIODIC_CHECK_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    run_silent_check_and_prefetch(&app, &handle).await;
                }
                _ = handle.resume_notify.notified() => {
                    let elapsed = handle.elapsed_ms();
                    let last = handle.last_check_token.load(Ordering::Relaxed);
                    if should_trigger_resume(elapsed, last) {
                        run_silent_check_and_prefetch(&app, &handle).await;
                    }
                }
            }
        }
    });
}

/// 手动检查/安装前抢占可能正在运行的后台静默任务，并在有界超时内等待获取操作互斥锁。
pub(crate) async fn acquire_manual_operation<'a>(
    app: &AppHandle,
    state: &'a UpdaterState,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.preempt_silent().await;
    }
    state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
}

/// 手动或后台检查成功后刷新节流时间戳（失败时不刷新，恢复网络后可立即重试）。
pub(crate) fn mark_checked(app: &AppHandle) {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.record_checked();
    }
}

/// 窗口重新聚焦或 macOS `Reopen` 时唤醒后台调度器（非阻塞，内部自动节流）。
pub fn notify_window_resumed(app: &AppHandle) {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.resume_notify.notify_one();
    }
}

async fn inspect_install_record_on_startup(app: &AppHandle) -> bool {
    let current = app_version(app);
    let dir = app.path().app_data_dir().ok();
    let outcome = evaluate_install_record_in_dir(dir.as_deref(), &current, now_unix_ms()).await;
    let resume_local_hub = outcome.resume_local_hub();
    match outcome {
        InstallRecordOutcome::ClearedUpgraded { target_version, .. } => {
            tracing::info!(
                target = %target_version,
                current = %current,
                resume_local_hub,
                "检测到更新已生效，已清理安装记录"
            );
        }
        InstallRecordOutcome::Suppressed {
            record, message, ..
        } => {
            tracing::warn!(
                target = %record.target_version,
                attempts = record.attempts,
                "检测到上次更新未生效，已抑制后台静默循环"
            );
            let state = app.state::<UpdaterState>();
            if matches!(state.snapshot(&current), UpdateStateDto::Idle { .. }) {
                publish(app, &state, UpdateStateDto::Error { current, message });
            }
        }
        InstallRecordOutcome::Pending { .. } | InstallRecordOutcome::None => {}
    }
    resume_local_hub
}

async fn run_silent_check_and_prefetch(app: &AppHandle, handle: &SchedulerHandle) {
    if !is_configured() {
        return;
    }
    let dir = app.path().app_data_dir().ok();
    let cfg = load_update_config(app).await;
    if !cfg.auto_check {
        return;
    }
    let state = app.state::<UpdaterState>();
    // 先订阅取消令牌再置位 `silent_active` 并抢锁，避免与手动 `preempt_silent` 在入口交错时漏判抢占或漏收取消。
    let mut cancel_rx = handle.subscribe_cancel();
    handle.silent_active.store(true, Ordering::Release);
    let mut silent_guard = SilentActiveGuard {
        op_guard: None,
        handle,
    };
    if cancel_rx.has_changed().unwrap_or(false) {
        return;
    }
    let Some(op_guard) = state.try_lock_operation() else {
        return;
    };
    silent_guard.op_guard = Some(op_guard);
    if cancel_rx.has_changed().unwrap_or(false) {
        return;
    }

    let current = app_version(app);
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints();
    let checked = tokio::select! {
        biased;
        _ = cancel_rx.changed() => return,
        res = check_sources(app, &base_endpoints, &cfg, proxy.as_ref()) => res,
    };
    let (mut update, winning_prefix) = match checked {
        Ok(ProbeOutcome::Found {
            release,
            winning_prefix,
        }) => {
            handle.record_checked();
            (release, winning_prefix)
        }
        Ok(ProbeOutcome::UpToDate { official_error }) => {
            if official_error.is_none() {
                handle.record_checked();
            }
            return;
        }
        Err(err) => {
            tracing::debug!(error = %err, "后台静默检查更新失败，稍后自动重试");
            return;
        }
    };

    let version = update.version.clone();
    let notes = super::release_notes(&update);
    let record = load_install_record_in_dir(dir.as_deref()).await;
    if cancel_rx.has_changed().unwrap_or(false) {
        return;
    }
    let already_ready = state.with_pending(|p| p.is_some_and(|item| item.is_ready_for(&version)));
    match decide_silent_action(
        record.as_ref(),
        &current,
        &version,
        already_ready,
        now_unix_ms(),
    ) {
        SilentAction::Noop => {}
        SilentAction::Suppress { message } => {
            if cancel_rx.has_changed().unwrap_or(false) {
                return;
            }
            tracing::warn!(target = %version, "命中 install_record 防循环抑制，跳过后台静默预下载");
            super::replace_pending(&state, None);
            publish(app, &state, UpdateStateDto::Error { current, message });
        }
        SilentAction::Prefetch => {
            let writable = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return,
                res = check_install_location_writable() => res,
            };
            if let Err(message) = writable {
                if cancel_rx.has_changed().unwrap_or(false) {
                    return;
                }
                tracing::warn!(target = %version, "当前安装目录不可写，跳过后台静默预下载");
                super::replace_pending(&state, None);
                publish(app, &state, UpdateStateDto::Error { current, message });
                return;
            }
            let Some(cache_dir) = update_cache_dir(app) else {
                return;
            };
            let downloaded = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return,
                res = download_update_bytes(
                    &mut update,
                    winning_prefix.as_deref(),
                    &cfg,
                    proxy.as_ref(),
                    |_| {},
                ) => res,
            };
            let result = match downloaded {
                Ok(bytes) => {
                    cache_downloaded_bytes(cache_dir, version.clone(), bytes)
                        .await
                        .1
                }
                Err(err) => Err(err),
            };
            match result {
                Ok(cached) => {
                    if cancel_rx.has_changed().unwrap_or(false) {
                        super::cache::remove_cache_file(Some(cached));
                        return;
                    }
                    super::replace_pending(
                        &state,
                        Some(PendingUpdate {
                            update,
                            winning_prefix,
                            ready_file: Some(cached),
                        }),
                    );
                    publish(
                        app,
                        &state,
                        UpdateStateDto::Ready {
                            current,
                            version,
                            notes,
                        },
                    );
                }
                Err(err) => {
                    tracing::warn!(version = %version, error = %err, "后台静默预下载失败，静默退回等待下次重试");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_updater::{INSTALL_GRACE_MS, MAX_AUTO_INSTALL_ATTEMPTS, UpdaterCore};

    #[test]
    fn silent_action_suppresses_readonly_dmg_loop_and_skips_ready_version() {
        let t0 = 1_700_000_000_000_u64;
        let record = InstallRecord {
            from_version: "0.7.0".into(),
            target_version: "0.8.0".into(),
            attempts: MAX_AUTO_INSTALL_ATTEMPTS,
            last_attempt_ms: t0,
            resume_local_hub: false,
        };
        match decide_silent_action(Some(&record), "0.7.0", "v0.8.0", false, t0 + 1_000) {
            SilentAction::Suppress { message } => {
                assert!(message.contains("0.8.0"));
                if cfg!(target_os = "macos") {
                    assert!(message.contains("只读磁盘映像"));
                } else {
                    assert!(message.contains("安装目录写权限"));
                }
            }
            other => panic!("expected Suppress, got {other:?}"),
        }
        assert_eq!(
            decide_silent_action(Some(&record), "0.7.0", "0.8.1", false, t0 + 1_000),
            SilentAction::Prefetch
        );
        let grace_record = InstallRecord {
            from_version: "0.7.0".into(),
            target_version: "0.8.0".into(),
            attempts: 1,
            last_attempt_ms: t0,
            resume_local_hub: false,
        };
        assert!(matches!(
            decide_silent_action(
                Some(&grace_record),
                "0.7.0",
                "0.8.0",
                false,
                t0 + INSTALL_GRACE_MS
            ),
            SilentAction::Suppress { .. }
        ));
        assert_eq!(
            decide_silent_action(None, "0.7.0", "0.8.0", true, t0 + 1_000),
            SilentAction::Noop
        );
        assert_eq!(
            decide_silent_action(None, "0.7.0", "0.8.0", false, t0 + 1_000),
            SilentAction::Prefetch
        );
    }

    #[test]
    fn resume_trigger_enforces_initial_delay_and_monotonic_throttle() {
        assert!(!should_trigger_resume(5_000, 0));
        assert!(should_trigger_resume(20_000, 0));
        // 即使检查恰好发生在 t=0，token=1 也与「从未检查(0)」区分开。
        assert!(!should_trigger_resume(20_000, 1));
        assert!(should_trigger_resume(RESUME_THROTTLE_MS, 1));
        assert!(!should_trigger_resume(60_000, 20_000 + 1));
        assert!(should_trigger_resume(
            20_000 + RESUME_THROTTLE_MS,
            20_000 + 1
        ));
    }

    #[tokio::test]
    async fn preempt_silent_cancels_inflight_watcher_and_hands_over_bounded_lock() {
        let handle = Arc::new(SchedulerHandle::new(Instant::now()));
        let core = Arc::new(UpdaterCore::<()>::default());
        let mut rx = handle.subscribe_cancel();
        let entered = Arc::new(Notify::new());
        let entered_tx = Arc::clone(&entered);
        let h2 = Arc::clone(&handle);
        let core2 = Arc::clone(&core);
        let silent = tokio::spawn(async move {
            h2.silent_active.store(true, Ordering::Release);
            let op_guard = core2.try_lock_operation();
            let _guard = SilentActiveGuard {
                op_guard,
                handle: &h2,
            };
            entered_tx.notify_one();
            let _ = rx.changed().await;
        });
        entered.notified().await;
        handle.preempt_silent().await;
        assert!(!handle.silent_active.load(Ordering::Acquire));
        assert!(
            core.lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
                .await
                .is_some()
        );
        let _ = silent.await;
    }
}
