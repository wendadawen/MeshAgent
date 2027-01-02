//! 桌面端应用内自动更新管理器：完全复用 `mesh-updater` 流式 minisign 验签与镜像路由，零 Tauri 依赖。

mod install;
mod prefetch;
mod schedule;
mod ui_hot;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    ProbeOutcome, ResolvedUiBundle, SetUpdateConfigInput, UPDATES_CACHE_DIR, UpdateErrorReason,
    UpdateKind, UpdateStateDto, UpdateTarget, UpdaterConfig, UpdaterCore, apply_config_in_dir,
    format_suppressed_message, is_same_version, is_version_suppressed, load_config_in_dir,
    load_install_record_in_dir, now_unix_ms,
};
use serde::Deserialize;

use crate::commands::{CoreConfig, HostEvent, HostEventSink};
use crate::local_hub::{LocalHub, LocalHubRuntimeSummary};
use install::{check_install_location_writable, execute_archive_install};
use prefetch::PrefetchSlot;
use schedule::DeferredSlot;
pub(crate) use ui_hot::PendingDesktopRelease;

pub(crate) const MANUAL_UPDATE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// 后台检查执行结果：用于区分「实际完成网络探测（应更新冷却时间戳）」与「因忙/禁用/已预约跳过」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BgCheckOutcome {
    Skipped,
    Ran,
}

/// 前端发起安装更新时的策略参数（空对象走默认智能分流）。
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallOptions {
    /// 强制停止并重启内嵌 Hub（仅在用户明确选择中断任务立即重启时为 true）。
    #[serde(default)]
    pub force_hub_restart: bool,
    /// 若本机有任务在跑则预约等待空闲后自动安装（协议变更或用户主动延迟时使用）。
    #[serde(default)]
    pub defer_if_busy: bool,
    /// 前端当前观测到的本机活跃会话数（兼容尚未落盘 `activity.json` 的旧版 Hub）。
    #[serde(default)]
    pub local_sessions_busy: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallStrategy {
    StopAndRestartHub,
    PreserveRunningHub,
    DeferUntilIdle { active_work: usize },
}

/// 纯函数决策本次桌面更新的安装策略（前后端解耦热更新的核心分流规则）。
pub(crate) fn decide_install_strategy(
    summary: &LocalHubRuntimeSummary,
    target_protocol_version: Option<u16>,
    opts: InstallOptions,
) -> InstallStrategy {
    if summary.state == crate::local_hub::HubState::Stopped || opts.force_hub_restart {
        return InstallStrategy::StopAndRestartHub;
    }
    let active_work = summary.active_work().max(opts.local_sessions_busy);
    // 活跃状态未知（activity.json 缺失/损坏/PID 失配）时保守视为忙碌，严禁自动停服。
    let activity_unknown = !summary.activity_known;
    if !activity_unknown && active_work == 0 {
        return InstallStrategy::StopAndRestartHub;
    }
    let hub_proto = summary.protocol_version.unwrap_or(PROTOCOL_VERSION);
    let release_proto = target_protocol_version.unwrap_or(PROTOCOL_VERSION);
    if opts.defer_if_busy || release_proto != hub_proto {
        InstallStrategy::DeferUntilIdle {
            active_work: active_work.max(1),
        }
    } else {
        InstallStrategy::PreserveRunningHub
    }
}

pub struct PendingDesktopUpdate {
    pub(crate) release: PendingDesktopRelease,
    pub(crate) cached_path: Option<PathBuf>,
}

pub struct UpdaterManager {
    pub(crate) config: CoreConfig,
    pub(crate) local_hub: Arc<LocalHub>,
    pub(crate) sink: HostEventSink,
    pub(crate) core: UpdaterCore<PendingDesktopUpdate>,
    pub(crate) active_ui: Mutex<Option<ResolvedUiBundle>>,
    deferred: Mutex<DeferredSlot>,
    prefetch: PrefetchSlot,
    probe_epoch: AtomicU64,
}

impl UpdaterManager {
    pub fn new(config: CoreConfig, local_hub: Arc<LocalHub>, sink: HostEventSink) -> Arc<Self> {
        let mgr = Arc::new(Self {
            config,
            local_hub,
            sink,
            core: UpdaterCore::default(),
            active_ui: Mutex::new(None),
            deferred: Mutex::new(DeferredSlot::default()),
            prefetch: PrefetchSlot::default(),
            probe_epoch: AtomicU64::default(),
        });
        schedule::start_background_scheduler(Arc::clone(&mgr));
        mgr
    }

    pub fn notify_window_resumed(self: &Arc<Self>) {
        schedule::notify_window_resumed(self);
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.config.app_cache_dir.join(UPDATES_CACHE_DIR)
    }

    pub fn state_snapshot(&self) -> UpdateStateDto {
        self.core.snapshot(&self.effective_version())
    }

    pub(crate) fn publish(&self, next: UpdateStateDto) -> UpdateStateDto {
        self.core.publish(next, |event| {
            self.sink.emit_bridge(event);
        })
    }

    pub(crate) fn publish_if(
        &self,
        pred: impl FnOnce(Option<&UpdateStateDto>) -> bool,
        next: UpdateStateDto,
    ) -> Option<UpdateStateDto> {
        self.core.publish_if(pred, next, |event| {
            self.sink.emit_bridge(event);
        })
    }

    pub(crate) fn fail(
        &self,
        code: ErrorCode,
        reason: UpdateErrorReason,
        target: Option<UpdateTarget>,
        message: String,
    ) -> ErrorPayload {
        self.publish(UpdateStateDto::Error {
            current: self.effective_version(),
            message: message.clone(),
            reason,
            target,
        });
        ErrorPayload::new(code, message)
    }

    pub async fn get_config(&self) -> UpdaterConfig {
        load_config_in_dir(Some(self.config.app_data_dir.as_path())).await
    }

    pub async fn set_config(
        &self,
        input: SetUpdateConfigInput,
    ) -> Result<UpdaterConfig, ErrorPayload> {
        let Some(_guard) = self
            .core
            .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
            .await
        else {
            return Err(ErrorPayload::new(
                ErrorCode::RateLimited,
                "正在更新，请稍后重试",
            ));
        };
        self.probe_epoch.fetch_add(1, Ordering::Relaxed);
        apply_config_in_dir(Some(self.config.app_data_dir.as_path()), input)
            .await
            .map_err(|err| {
                err.into_coded(
                    ErrorCode::InvalidInput,
                    ErrorCode::Storage,
                    ErrorPayload::new,
                )
            })
    }

    pub async fn check_manual(&self) -> Result<UpdateStateDto, ErrorPayload> {
        let Some(_guard) = self
            .core
            .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
            .await
        else {
            return Err(ErrorPayload::new(
                ErrorCode::RateLimited,
                "正在执行其他更新操作，请稍候重试",
            ));
        };
        // 手动检查切换状态前必须先撤掉旧预约守望，杜绝界面已离开等待态但后台仍暗中重启。
        self.clear_deferred_watcher();
        let current = self.effective_version();
        self.publish(UpdateStateDto::Checking {
            current: current.clone(),
        });
        let cfg = self.get_config().await;
        let outcome = self.check_desktop_or_ui(&cfg).await;
        self.apply_manual_check_outcome(&current, outcome).await
    }

    async fn apply_manual_check_outcome(
        &self,
        current: &str,
        outcome: Result<ProbeOutcome<PendingDesktopRelease>, String>,
    ) -> Result<UpdateStateDto, ErrorPayload> {
        self.probe_epoch.fetch_add(1, Ordering::Relaxed);
        match outcome {
            Ok(ProbeOutcome::Found { release, .. }) => {
                let notes = release.notes();
                let version = release.version().to_owned();
                let protocol_version = release.protocol_version();
                let update_kind = Some(release.update_kind());
                self.prefetch.cancel_if_different(&release);
                let cached = self.find_verified_pending_cache(&release).await;
                let ready = cached.is_some();
                self.replace_pending(Some(PendingDesktopUpdate {
                    release,
                    cached_path: cached,
                }));
                let next = if ready {
                    UpdateStateDto::Ready {
                        current: current.to_owned(),
                        version,
                        notes,
                        protocol_version,
                        update_kind,
                    }
                } else {
                    UpdateStateDto::Available {
                        current: current.to_owned(),
                        version,
                        notes,
                        protocol_version,
                        update_kind,
                    }
                };
                Ok(self.publish(next))
            }
            Ok(ProbeOutcome::UpToDate { official_error }) => {
                if let Some(err) = official_error {
                    if self.core.with_pending(|p| p.is_some()) {
                        tracing::warn!(
                            error = %err,
                            "镜像报告已是最新但官方源未确认，保留既有待安装更新提示"
                        );
                        return Ok(self.publish_restored_pending(current));
                    }
                    return Err(self.fail(
                        ErrorCode::Unknown,
                        UpdateErrorReason::Check,
                        None,
                        format!("无法向官方源确认更新状态: {err}"),
                    ));
                }
                self.prefetch.cancel_all();
                self.replace_pending(None);
                Ok(self.publish(UpdateStateDto::UpToDate {
                    current: current.to_owned(),
                }))
            }
            Err(err) => Err(self.fail(
                ErrorCode::Unknown,
                UpdateErrorReason::Check,
                None,
                format!("检查更新失败: {err}"),
            )),
        }
    }

    pub async fn install_manual(
        self: &Arc<Self>,
        opts: InstallOptions,
    ) -> Result<(), ErrorPayload> {
        self.install_inner(opts, None).await
    }

    pub(super) async fn install_from_watcher(
        self: &Arc<Self>,
        generation: u64,
        opts: InstallOptions,
    ) -> Result<(), ErrorPayload> {
        self.install_inner(opts, Some(generation)).await
    }

    async fn install_inner(
        self: &Arc<Self>,
        opts: InstallOptions,
        from_watcher_gen: Option<u64>,
    ) -> Result<(), ErrorPayload> {
        let Some(_guard) = self
            .core
            .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
            .await
        else {
            return Err(ErrorPayload::new(
                ErrorCode::RateLimited,
                "正在执行其他更新操作，请稍候重试",
            ));
        };
        self.probe_epoch.fetch_add(1, Ordering::Relaxed);
        let from_watcher = from_watcher_gen.is_some();
        match from_watcher_gen {
            Some(generation) => {
                if !self.take_deferred_for_install(generation) {
                    return Ok(());
                }
            }
            None => self.clear_deferred_watcher(),
        }
        let current = self.effective_version();
        let mut pending = match self.core.take_pending() {
            Some(p) => p,
            None => {
                let cfg = self.get_config().await;
                match self.check_desktop_or_ui(&cfg).await {
                    Ok(ProbeOutcome::Found { release, .. }) => PendingDesktopUpdate {
                        release,
                        cached_path: None,
                    },
                    Ok(ProbeOutcome::UpToDate { official_error }) => {
                        if let Some(err) = official_error {
                            return Err(self.fail(
                                ErrorCode::Unknown,
                                UpdateErrorReason::Check,
                                None,
                                format!("无法向官方源确认更新状态: {err}"),
                            ));
                        }
                        self.publish(UpdateStateDto::UpToDate { current });
                        return Ok(());
                    }
                    Err(err) => {
                        return Err(self.fail(
                            ErrorCode::Unknown,
                            UpdateErrorReason::Check,
                            None,
                            format!("检查更新失败: {err}"),
                        ));
                    }
                }
            }
        };

        let target = Some(pending.release.target());
        if let PendingDesktopRelease::Ui(ui_release) = pending.release.clone() {
            return self
                .install_ui_hot_update(current, pending, ui_release)
                .await;
        }

        let app_bundle =
            match check_install_location_writable(self.config.app_bundle_path.as_deref()) {
                Ok(path) => path,
                Err(msg) => {
                    self.core.set_pending(Some(pending));
                    return Err(self.fail(
                        ErrorCode::InvalidInput,
                        UpdateErrorReason::Install,
                        target,
                        msg,
                    ));
                }
            };

        let version = pending.release.version().to_owned();
        let notes = pending.release.notes();
        let protocol_version = pending.release.protocol_version();
        let cfg = self.get_config().await;
        let archive_path = match self
            .ensure_verified_archive(&current, &mut pending, &cfg)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                self.core.set_pending(Some(pending));
                return Err(self.fail(
                    ErrorCode::Unknown,
                    UpdateErrorReason::Download,
                    target,
                    format!("下载更新失败: {err}"),
                ));
            }
        };

        let summary = self.local_hub.runtime_summary().await;
        let effective_opts = if from_watcher {
            InstallOptions {
                force_hub_restart: false,
                defer_if_busy: true,
                // 活跃状态未知时保留前端传入的活跃会话数，严禁默认当 0 误杀任务。
                local_sessions_busy: if !summary.activity_known {
                    opts.local_sessions_busy
                } else {
                    0
                },
            }
        } else {
            opts
        };
        let result = match decide_install_strategy(&summary, protocol_version, effective_opts) {
            InstallStrategy::DeferUntilIdle { active_work } => Ok(Some(active_work)),
            _ => {
                self.publish(UpdateStateDto::Installing {
                    current: current.clone(),
                    version: version.clone(),
                    update_kind: Some(UpdateKind::Native),
                });
                execute_archive_install(
                    &self.local_hub,
                    &self.config.app_data_dir,
                    &app_bundle,
                    &archive_path,
                    &self.config.app_version,
                    &version,
                    install::InstallPolicy {
                        options: effective_opts,
                        protocol: protocol_version,
                    },
                )
                .await
            }
        };
        if let Ok(Some(active_work)) = result {
            self.core.set_pending(Some(PendingDesktopUpdate {
                release: pending.release,
                cached_path: Some(archive_path),
            }));
            let (generation, rx) = self.arm_deferred_watcher();
            self.publish(UpdateStateDto::WaitingIdle {
                current,
                version,
                active_work,
            });
            let watch_opts = InstallOptions {
                force_hub_restart: false,
                defer_if_busy: true,
                local_sessions_busy: opts.local_sessions_busy,
            };
            schedule::spawn_deferred_install_watcher(Arc::clone(self), generation, rx, watch_opts);
            return Ok(());
        }

        if let Err(err) = result {
            self.core.set_pending(Some(PendingDesktopUpdate {
                release: pending.release,
                cached_path: Some(archive_path),
            }));
            return Err(self.fail(ErrorCode::Unknown, UpdateErrorReason::Install, target, err));
        }

        let _ = tokio::fs::remove_file(&archive_path).await;
        self.publish(UpdateStateDto::Ready {
            current,
            version,
            notes,
            protocol_version,
            update_kind: Some(UpdateKind::Native),
        });
        self.sink.send(HostEvent::AppRelaunch {
            app_path: app_bundle.to_string_lossy().into_owned(),
        });
        Ok(())
    }

    /// 后台联网检查全程不占 `core.operation`，仅在写入结果时短暂加锁，不阻塞用户手动检查或立即更新。
    pub(super) async fn check_and_prefetch_background(self: &Arc<Self>) -> BgCheckOutcome {
        let Some(_guard) = self.core.try_lock_operation() else {
            return BgCheckOutcome::Skipped;
        };
        if self.has_active_deferred_watcher() {
            return BgCheckOutcome::Skipped;
        }
        let epoch = self
            .probe_epoch
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        drop(_guard);
        let cfg = self.get_config().await;
        if !cfg.auto_check {
            return BgCheckOutcome::Skipped;
        }
        let current = self.effective_version();
        let release = match self.check_desktop_or_ui(&cfg).await {
            Ok(ProbeOutcome::Found { release, .. }) => release,
            Ok(ProbeOutcome::UpToDate { .. }) | Err(_) => return BgCheckOutcome::Ran,
        };
        self.commit_background_release(epoch, current, release, |release| {
            PrefetchSlot::spawn_background(Arc::clone(self), release, cfg);
        })
        .await
    }

    /// 只在当前代次仍有效时提交结果并登记预下载，实际下载不持锁。
    async fn commit_background_release(
        &self,
        epoch: u64,
        current: String,
        release: PendingDesktopRelease,
        prefetch: impl FnOnce(PendingDesktopRelease),
    ) -> BgCheckOutcome {
        let Some(_guard) = self.core.try_lock_operation() else {
            return BgCheckOutcome::Skipped;
        };
        if self.probe_epoch.load(Ordering::Relaxed) != epoch
            || self.has_active_deferred_watcher()
            || self.effective_version() != current
        {
            return BgCheckOutcome::Skipped;
        }
        if matches!(release, PendingDesktopRelease::Native(_)) {
            let suppressed = load_install_record_in_dir(Some(self.config.app_data_dir.as_path()))
                .await
                .is_some_and(|rec| {
                    is_version_suppressed(
                        &rec,
                        &self.config.app_version,
                        release.version(),
                        now_unix_ms(),
                    )
                });
            if suppressed {
                self.publish(UpdateStateDto::Error {
                    current,
                    message: format_suppressed_message(release.version()),
                    reason: UpdateErrorReason::NotApplied,
                    target: Some(release.target()),
                });
                return BgCheckOutcome::Ran;
            }
        }
        let version = release.version().to_owned();
        if self.has_ready_for(&release) || self.prefetch.is_downloading(&release) {
            return BgCheckOutcome::Ran;
        }
        self.replace_pending(Some(PendingDesktopUpdate {
            release: release.clone(),
            cached_path: None,
        }));
        self.publish(UpdateStateDto::Available {
            current,
            version,
            notes: release.notes(),
            protocol_version: release.protocol_version(),
            update_kind: Some(release.update_kind()),
        });
        prefetch(release);
        BgCheckOutcome::Ran
    }

    fn restored_pending_state(&self, current: &str) -> UpdateStateDto {
        self.core
            .with_pending(|p| {
                p.as_ref().map(|item| {
                    let version = item.release.version().to_owned();
                    let notes = item.release.notes();
                    let protocol_version = item.release.protocol_version();
                    let update_kind = Some(item.release.update_kind());
                    if item.cached_path.as_ref().is_some_and(|f| f.is_file()) {
                        UpdateStateDto::Ready {
                            current: current.to_owned(),
                            version,
                            notes,
                            protocol_version,
                            update_kind,
                        }
                    } else {
                        UpdateStateDto::Available {
                            current: current.to_owned(),
                            version,
                            notes,
                            protocol_version,
                            update_kind,
                        }
                    }
                })
            })
            .unwrap_or_else(|| UpdateStateDto::Idle {
                current: current.to_owned(),
            })
    }

    fn publish_restored_pending(&self, current: &str) -> UpdateStateDto {
        self.publish(self.restored_pending_state(current))
    }

    fn has_ready_for(&self, release: &PendingDesktopRelease) -> bool {
        self.core.with_pending(|p| {
            p.as_ref().is_some_and(|item| {
                item.release.update_kind() == release.update_kind()
                    && is_same_version(item.release.version(), release.version())
                    && item.cached_path.as_ref().is_some_and(|f| f.is_file())
            })
        })
    }

    fn replace_pending(&self, next: Option<PendingDesktopUpdate>) {
        let keep = next.as_ref().and_then(|item| item.cached_path.clone());
        if let Some(old) = self.core.take_pending()
            && let Some(old_path) = old.cached_path
            && Some(&old_path) != keep.as_ref()
        {
            tokio::spawn(async move {
                let _ = tokio::fs::remove_file(old_path).await;
            });
        }
        self.core.set_pending(next);
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
