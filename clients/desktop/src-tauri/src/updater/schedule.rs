//! 桌面端后台静默更新调度：启动延迟检查、每小时轮询、窗口恢复节流与静默预下载至 `Ready` 态。
//!
//! 全程复用 `UpdaterCore` 操作互斥锁，不与用户手动检查/安装冲突；
//! 静默检查与预下载期间不向外发射 `Checking` / `Downloading` / `Error` 干扰用户，
//! 仅在命中 `install_record` 防循环抑制时给出提示，或在预下载验签完成后发布 `Ready` 态。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mesh_updater::{
    InstallRecord, InstallRecordOutcome, UpdateStateDto, evaluate_install_record_in_dir,
    format_suppressed_message, is_version_suppressed, load_config_in_dir,
    load_install_record_in_dir, now_unix_ms, system_proxy_url,
};
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;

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

/// 后台调度器共享状态句柄。
pub struct SchedulerHandle {
    started_ms: u64,
    last_check_ms: AtomicU64,
    resume_notify: Notify,
}

impl SchedulerHandle {
    fn new(started_ms: u64) -> Self {
        Self {
            started_ms,
            last_check_ms: AtomicU64::new(0),
            resume_notify: Notify::new(),
        }
    }
}

/// 静默检查后的动作决策（纯函数，便于单测直接覆盖所有状态转换与防循环分支）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SilentAction {
    /// 无需动作（无新版本或同版本已预下载就绪）。
    Noop,
    /// 命中 `install_record` 防循环抑制，跳过预下载并提示用户手动处理。
    Suppress { message: String },
    /// 静默预下载并验签至 `Ready` 态。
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

/// 将静默预下载的结果转换为待发布状态与是否应保留预下载字节。
pub(crate) fn apply_prefetch_result(
    current: String,
    version: String,
    notes: Option<String>,
    result: Result<Vec<u8>, String>,
) -> (Option<Vec<u8>>, Option<UpdateStateDto>) {
    match result {
        Ok(bytes) => (
            Some(bytes),
            Some(UpdateStateDto::Ready {
                current,
                version,
                notes,
            }),
        ),
        Err(_) => (None, None),
    }
}

/// 在桌面端 `setup()` 阶段启动后台静默更新调度与启动期 `install_record` 自检。
pub fn start_background_scheduler(app: AppHandle) {
    let handle = Arc::new(SchedulerHandle::new(now_unix_ms()));
    app.manage(Arc::clone(&handle));

    let startup_app = app.clone();
    tauri::async_runtime::spawn(async move {
        inspect_install_record_on_startup(&startup_app).await;
    });

    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_CHECK_DELAY).await;
        run_silent_check_and_prefetch(&app, &handle).await;

        let mut interval = tokio::time::interval(PERIODIC_CHECK_INTERVAL);
        // 消耗首个立即触发的 tick，避免刚做完启动检查立刻重复一次。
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
    if !is_configured(app) {
        return;
    }
    let dir = app.path().app_data_dir().ok();
    let cfg = load_config_in_dir(dir.as_deref()).await;
    if !cfg.auto_check {
        return;
    }
    let state = app.state::<UpdaterState>();
    let Some(_guard) = state.try_lock_operation() else {
        return;
    };
    handle.last_check_ms.store(now_unix_ms(), Ordering::Relaxed);

    let current = app.package_info().version.to_string();
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints(app);
    let checked = check_sources(app, &base_endpoints, &cfg, proxy.as_ref()).await;
    let Ok((Some(mut update), winning_prefix)) = checked else {
        if let Err(err) = checked {
            tracing::debug!(error = %err, "后台静默检查更新失败，稍后自动重试");
        }
        return;
    };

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
            let original_url = update.download_url.clone();
            let result = download_update_bytes(
                &mut update,
                winning_prefix.as_deref(),
                &cfg,
                proxy.as_ref(),
                |_| {},
            )
            .await;
            update.download_url = original_url;
            if let Err(ref err) = result {
                tracing::warn!(version = %version, error = %err, "后台静默预下载失败，静默退回等待下次重试");
            }
            let (ready_bytes, maybe_state) = apply_prefetch_result(current, version, notes, result);
            if let Some(bytes) = ready_bytes {
                state.set_pending(Some(PendingUpdate {
                    update,
                    winning_prefix,
                    ready_bytes: Some(bytes),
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
                assert!(message.contains("只读磁盘映像"));
            }
            other => panic!("expected Suppress, got {other:?}"),
        }
        // 新版本号不被旧失败记录抑制
        assert_eq!(
            decide_silent_action(Some(&record), "0.7.0", "0.8.1", false, t0 + 1_000),
            SilentAction::Prefetch
        );
        // 单次失败超过宽限期也触发抑制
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
        // 同版本已经预下载就绪时跳过重复下载
        assert_eq!(
            decide_silent_action(None, "0.7.0", "0.8.0", true, t0 + 1_000),
            SilentAction::Noop
        );
        // 正常首次发现新版本触发静默预下载
        assert_eq!(
            decide_silent_action(None, "0.7.0", "0.8.0", false, t0 + 1_000),
            SilentAction::Prefetch
        );
    }

    #[test]
    fn prefetch_result_transitions_to_ready_or_stays_silent_on_error() {
        let (bytes, state) = apply_prefetch_result(
            "0.7.0".into(),
            "0.8.0".into(),
            Some("修复若干问题".into()),
            Ok(vec![1, 2, 3]),
        );
        assert_eq!(bytes, Some(vec![1, 2, 3]));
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

        let (bytes_err, state_err) = apply_prefetch_result(
            "0.7.0".into(),
            "0.8.0".into(),
            Some("notes".into()),
            Err("network timeout".into()),
        );
        assert!(bytes_err.is_none());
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
}
