//! 桌面端后台静默更新调度：启动期同步核对安装记录、每小时轮询、窗口恢复节流与静默预下载落盘。
//!
//! 后台静默任务支持被用户手动检查/安装即时抢占取消，绝不长期持锁吞掉手动操作；
//! 静默检查失败不推进节流时间戳，静默预下载落盘缓存目录而非堆内存常驻。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use mesh_updater::{
    InstallRecord, InstallRecordOutcome, UpdateStateDto, evaluate_install_record_in_dir,
    format_suppressed_message, is_version_suppressed, load_config_in_dir,
    load_install_record_in_dir, now_unix_ms, system_proxy_url,
};
use tauri::{AppHandle, Manager};
use tokio::sync::{Notify, watch};

use super::cache::{
    CachedUpdateFile, check_install_location_writable, cleanup_stale_update_cache,
    remove_cache_file, update_cache_dir, write_update_cache,
};
use super::{
    PendingUpdate, UpdaterState, check_sources, configured_endpoints, download_update_bytes,
    is_configured, publish,
};

/// 桌面端启动后延迟多久执行首次后台静默检查（避开首屏渲染与连接初始化峰值）。
pub const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(15);

/// 后台静默检查周期（1 小时）。
pub const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// 窗口重新聚焦/休眠唤醒触发检查的最小节流间隔（15 分钟）。
pub const RESUME_THROTTLE_MS: u64 = 15 * 60 * 1000;

/// 抢占后台静默任务等待其释放锁的最长超时。
const PREEMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 后台调度器共享状态句柄。
pub struct SchedulerHandle {
    started_ms: u64,
    last_check_ms: AtomicU64,
    resume_notify: Notify,
    silent_active: AtomicBool,
    silent_done: Notify,
    cancel_tx: watch::Sender<u64>,
}

impl SchedulerHandle {
    fn new(started_ms: u64) -> Self {
        let (cancel_tx, _) = watch::channel(0_u64);
        Self {
            started_ms,
            last_check_ms: AtomicU64::new(0),
            resume_notify: Notify::new(),
            silent_active: AtomicBool::new(false),
            silent_done: Notify::new(),
            cancel_tx,
        }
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

/// 判断窗口恢复/唤醒事件是否应该触发一次节流后的后台检查。
pub(crate) fn should_trigger_resume(now_ms: u64, last_check_ms: u64, started_ms: u64) -> bool {
    let min_delay_ms = u64::try_from(INITIAL_CHECK_DELAY.as_millis()).unwrap_or(15_000);
    if now_ms.saturating_sub(started_ms) < min_delay_ms {
        return false;
    }
    last_check_ms == 0 || now_ms.saturating_sub(last_check_ms) >= RESUME_THROTTLE_MS
}

/// 将静默预下载落盘的结果转换为待发布状态。
pub(crate) fn apply_prefetch_result(
    current: String,
    version: String,
    notes: Option<String>,
    result: Result<CachedUpdateFile, String>,
) -> (Option<CachedUpdateFile>, Option<UpdateStateDto>) {
    match result {
        Ok(cached) => (
            Some(cached),
            Some(UpdateStateDto::Ready {
                current,
                version,
                notes,
            }),
        ),
        Err(_) => (None, None),
    }
}

/// 在桌面端 `setup()` 阶段同步核对启动期 `install_record`、清理旧缓存并启动后台静默更新调度。
pub fn start_background_scheduler(app: AppHandle) {
    let handle = Arc::new(SchedulerHandle::new(now_unix_ms()));
    app.manage(Arc::clone(&handle));

    // 在前端首次调用 mesh_update_state / mesh_update_check 前同步核对，消除启动竞态闪烁。
    tauri::async_runtime::block_on(inspect_install_record_on_startup(&app));
    cleanup_stale_update_cache(&app);

    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_CHECK_DELAY).await;
        // 若冷启动期间前端已手动检查成功，跳过 15 秒重复检查。
        if handle.last_check_ms.load(Ordering::Relaxed) == 0 {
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
                    let now = now_unix_ms();
                    let last = handle.last_check_ms.load(Ordering::Relaxed);
                    if should_trigger_resume(now, last, handle.started_ms) {
                        run_silent_check_and_prefetch(&app, &handle).await;
                    }
                }
            }
        }
    });
}

/// 手动检查/安装前抢占可能正在运行的后台静默任务。
pub(crate) async fn preempt_silent_task(app: &AppHandle) {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.preempt_silent().await;
    }
}

/// 手动或后台检查成功后刷新节流时间戳（失败时不刷新，恢复网络后可立即重试）。
pub(crate) fn mark_checked(app: &AppHandle) {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.last_check_ms.store(now_unix_ms(), Ordering::Relaxed);
    }
}

/// 窗口重新聚焦或 macOS `Reopen` 时唤醒后台调度器（非阻塞，内部自动节流）。
pub fn notify_window_resumed(app: &AppHandle) {
    if let Some(handle) = app.try_state::<Arc<SchedulerHandle>>() {
        handle.resume_notify.notify_one();
    }
}

async fn inspect_install_record_on_startup(app: &AppHandle) {
    let current = app.package_info().version.to_string();
    let dir = app.path().app_data_dir().ok();
    match evaluate_install_record_in_dir(dir.as_deref(), &current, now_unix_ms()).await {
        InstallRecordOutcome::ClearedUpgraded { target_version } => {
            tracing::info!(target = %target_version, current = %current, "检测到更新已生效，已清理安装记录");
        }
        InstallRecordOutcome::Suppressed { record, message } => {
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
}

async fn run_silent_check_and_prefetch(app: &AppHandle, handle: &SchedulerHandle) {
    if !is_configured() {
        return;
    }
    let dir = app.path().app_data_dir().ok();
    let cfg = load_config_in_dir(dir.as_deref()).await;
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

    let current = app.package_info().version.to_string();
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints();
    let checked = tokio::select! {
        biased;
        _ = cancel_rx.changed() => return,
        res = check_sources(app, &base_endpoints, &cfg, proxy.as_ref()) => res,
    };
    let Ok((Some(mut update), winning_prefix)) = checked else {
        if let Ok((None, _)) = checked {
            handle.last_check_ms.store(now_unix_ms(), Ordering::Relaxed);
        } else if let Err(err) = checked {
            tracing::debug!(error = %err, "后台静默检查更新失败，稍后自动重试");
        }
        return;
    };
    handle.last_check_ms.store(now_unix_ms(), Ordering::Relaxed);

    let version = update.version.clone();
    let notes = update.body.clone().filter(|s| !s.trim().is_empty());
    let record = load_install_record_in_dir(dir.as_deref()).await;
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
            tracing::warn!(target = %version, "命中 install_record 防循环抑制，跳过后台静默预下载");
            publish(app, &state, UpdateStateDto::Error { current, message });
        }
        SilentAction::Prefetch => {
            if let Err(message) = check_install_location_writable() {
                tracing::warn!(target = %version, "当前安装目录不可写，跳过后台静默预下载");
                publish(app, &state, UpdateStateDto::Error { current, message });
                return;
            }
            let Some(cache_dir) = update_cache_dir(app) else {
                return;
            };
            let original_url = update.download_url.clone();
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
            update.download_url = original_url;
            let result = match downloaded {
                Ok(bytes) => {
                    let ver = version.clone();
                    tokio::task::spawn_blocking(move || {
                        write_update_cache(&cache_dir, &ver, &bytes)
                            .map_err(|err| format!("写入更新缓存失败: {err}"))
                    })
                    .await
                    .unwrap_or_else(|err| Err(format!("写入更新缓存任务异常: {err}")))
                }
                Err(err) => Err(err),
            };
            if let Err(ref err) = result {
                tracing::warn!(version = %version, error = %err, "后台静默预下载失败，静默退回等待下次重试");
            }
            let (ready_file, maybe_state) = apply_prefetch_result(current, version, notes, result);
            if let Some(cached) = ready_file {
                if let Some(old) = state.take_pending()
                    && old.ready_file.as_ref().map(|c| &c.path) != Some(&cached.path)
                {
                    remove_cache_file(old.ready_file);
                }
                state.set_pending(Some(PendingUpdate {
                    update,
                    winning_prefix,
                    ready_file: Some(cached),
                }));
                if let Some(next_state) = maybe_state {
                    publish(app, &state, next_state);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_updater::{INSTALL_GRACE_MS, MAX_AUTO_INSTALL_ATTEMPTS};

    #[test]
    fn silent_action_suppresses_readonly_dmg_loop_and_skips_ready_version() {
        let t0 = 1_700_000_000_000_u64;
        let record = InstallRecord {
            from_version: "0.7.0".into(),
            target_version: "0.8.0".into(),
            attempts: MAX_AUTO_INSTALL_ATTEMPTS,
            last_attempt_ms: t0,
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
    fn prefetch_result_transitions_to_ready_or_stays_silent_on_error() {
        let pkg = CachedUpdateFile {
            path: std::path::PathBuf::from("/tmp/mesh-update-0.8.0.bin"),
            sha256: [7_u8; 32],
        };
        let (path, state) = apply_prefetch_result(
            "0.7.0".into(),
            "0.8.0".into(),
            Some("修复若干问题".into()),
            Ok(pkg.clone()),
        );
        assert_eq!(path, Some(pkg));
        match state {
            Some(UpdateStateDto::Ready {
                current,
                version,
                notes,
            }) => {
                assert_eq!(current, "0.7.0");
                assert_eq!(version, "0.8.0");
                assert_eq!(notes.as_deref(), Some("修复若干问题"));
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        let (path_err, state_err) = apply_prefetch_result(
            "0.7.0".into(),
            "0.8.0".into(),
            Some("notes".into()),
            Err("network timeout".into()),
        );
        assert!(path_err.is_none());
        assert!(state_err.is_none());
    }

    #[test]
    fn resume_trigger_enforces_initial_delay_and_throttle() {
        let started = 1_000_000_u64;
        assert!(!should_trigger_resume(started + 5_000, 0, started));
        assert!(should_trigger_resume(started + 20_000, 0, started));
        assert!(!should_trigger_resume(
            started + 60_000,
            started + 20_000,
            started
        ));
        assert!(should_trigger_resume(
            started + 20_000 + RESUME_THROTTLE_MS,
            started + 20_000,
            started
        ));
    }

    #[tokio::test]
    async fn preempt_silent_cancels_inflight_watcher_and_waits_guard_drop() {
        let handle = Arc::new(SchedulerHandle::new(0));
        let mut rx = handle.subscribe_cancel();
        handle.silent_active.store(true, Ordering::Release);
        let h2 = Arc::clone(&handle);
        let silent = tokio::spawn(async move {
            let _guard = SilentActiveGuard {
                op_guard: Some(()),
                handle: &h2,
            };
            let _ = rx.changed().await;
        });
        handle.preempt_silent().await;
        assert!(!handle.silent_active.load(Ordering::Acquire));
        let _ = silent.await;
    }
}
