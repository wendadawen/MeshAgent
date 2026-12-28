//! 桌面端应用内自动更新管理器：完全复用 `mesh-updater` 流式 minisign 验签与镜像路由，零 Tauri 依赖。

mod install;
mod schedule;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, SetUpdateConfigInput, UPDATES_CACHE_DIR, UpdateStateDto,
    UpdaterConfig, UpdaterCore, VerifiedDesktopRelease, apply_config_in_dir, check_desktop_update,
    download_verified_desktop_archive, format_suppressed_message, github_repo, is_same_version,
    is_version_suppressed, load_config_in_dir, load_install_record_in_dir, now_unix_ms,
    verify_cached_desktop_archive,
};
use serde::Deserialize;
use tokio::sync::watch;

use crate::commands::{CoreConfig, HostEvent, HostEventSink};
use crate::local_hub::{LocalHub, LocalHubRuntimeSummary};
use install::{check_install_location_writable, execute_archive_install};

pub(crate) const MANUAL_UPDATE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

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
    if !summary.running || opts.force_hub_restart {
        return InstallStrategy::StopAndRestartHub;
    }
    let active_work = summary.active_work().max(opts.local_sessions_busy);
    if active_work == 0 {
        return InstallStrategy::StopAndRestartHub;
    }
    let hub_proto = summary.protocol_version.unwrap_or(PROTOCOL_VERSION);
    let release_proto = target_protocol_version.unwrap_or(PROTOCOL_VERSION);
    if opts.defer_if_busy || release_proto != hub_proto {
        InstallStrategy::DeferUntilIdle { active_work }
    } else {
        InstallStrategy::PreserveRunningHub
    }
}

pub struct PendingDesktopUpdate {
    pub(crate) release: VerifiedDesktopRelease,
    pub(crate) cached_path: Option<PathBuf>,
}

pub struct UpdaterManager {
    pub(crate) config: CoreConfig,
    pub(crate) local_hub: Arc<LocalHub>,
    pub(crate) sink: HostEventSink,
    pub(crate) core: UpdaterCore<PendingDesktopUpdate>,
    deferred_cancel: Mutex<Option<watch::Sender<bool>>>,
}

impl UpdaterManager {
    pub fn new(config: CoreConfig, local_hub: Arc<LocalHub>, sink: HostEventSink) -> Arc<Self> {
        let mgr = Arc::new(Self {
            config,
            local_hub,
            sink,
            core: UpdaterCore::default(),
            deferred_cancel: Mutex::new(None),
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
        self.core.snapshot(&self.config.app_version)
    }

    pub(crate) fn publish(&self, next: UpdateStateDto) -> UpdateStateDto {
        self.core.publish(next, |event| {
            self.sink.emit_bridge(event);
        })
    }

    pub(crate) fn fail(&self, code: ErrorCode, message: String) -> ErrorPayload {
        self.publish(UpdateStateDto::Error {
            current: self.config.app_version.clone(),
            message: message.clone(),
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
        let current = self.config.app_version.clone();
        self.publish(UpdateStateDto::Checking {
            current: current.clone(),
        });
        let cfg = self.get_config().await;
        match check_desktop_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await {
            Ok(ProbeOutcome::Found { release, .. }) => {
                let notes = release.notes.clone();
                let version = release.version.clone();
                let protocol_version = release.protocol_version;
                let cached = self.find_verified_cache(&release).await;
                let ready = cached.is_some();
                self.replace_pending(Some(PendingDesktopUpdate {
                    release,
                    cached_path: cached,
                }));
                let next = if ready {
                    UpdateStateDto::Ready {
                        current,
                        version,
                        notes,
                        protocol_version,
                    }
                } else {
                    UpdateStateDto::Available {
                        current,
                        version,
                        notes,
                        protocol_version,
                    }
                };
                Ok(self.publish(next))
            }
            Ok(ProbeOutcome::UpToDate { official_error }) => {
                if official_error.is_none() {
                    self.replace_pending(None);
                }
                Ok(self.publish(UpdateStateDto::UpToDate { current }))
            }
            Err(err) => Err(self.fail(ErrorCode::Unknown, format!("检查更新失败: {err}"))),
        }
    }

    /// 取消已预约的「空闲后自动安装」，并恢复展示已就绪的待安装状态。
    pub fn cancel_deferred_install(&self) {
        self.clear_deferred_watcher();
        let current = self.config.app_version.clone();
        let restored = self.core.with_pending(|p| {
            p.as_ref().map(|item| {
                let version = item.release.version.clone();
                let notes = item.release.notes.clone();
                let protocol_version = item.release.protocol_version;
                if item.cached_path.as_ref().is_some_and(|f| f.is_file()) {
                    UpdateStateDto::Ready {
                        current: current.clone(),
                        version,
                        notes,
                        protocol_version,
                    }
                } else {
                    UpdateStateDto::Available {
                        current: current.clone(),
                        version,
                        notes,
                        protocol_version,
                    }
                }
            })
        });
        if let Some(next) = restored {
            self.publish(next);
        } else {
            self.publish(UpdateStateDto::Idle { current });
        }
    }

    fn clear_deferred_watcher(&self) {
        if let Ok(mut guard) = self.deferred_cancel.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(true);
        }
    }

    pub async fn install_manual(
        self: &Arc<Self>,
        opts: InstallOptions,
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
        self.clear_deferred_watcher();
        let current = self.config.app_version.clone();
        let app_bundle = check_install_location_writable(self.config.app_bundle_path.as_deref())
            .map_err(|msg| self.fail(ErrorCode::InvalidInput, msg))?;

        let mut pending = match self.core.take_pending() {
            Some(p) => p,
            None => {
                let cfg = self.get_config().await;
                match check_desktop_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await {
                    Ok(ProbeOutcome::Found { release, .. }) => PendingDesktopUpdate {
                        release,
                        cached_path: None,
                    },
                    Ok(ProbeOutcome::UpToDate { .. }) => {
                        self.publish(UpdateStateDto::UpToDate { current });
                        return Ok(());
                    }
                    Err(err) => {
                        return Err(self.fail(ErrorCode::Unknown, format!("检查更新失败: {err}")));
                    }
                }
            }
        };

        let version = pending.release.version.clone();
        let notes = pending.release.notes.clone();
        let protocol_version = pending.release.protocol_version;
        let cfg = self.get_config().await;

        let archive_path = if let Some(cached) = pending.cached_path.as_ref()
            && verify_cached_desktop_archive(cached, EMBEDDED_PUBKEY, &pending.release.signature)
                .await
        {
            cached.clone()
        } else {
            self.publish(UpdateStateDto::Downloading {
                current: current.clone(),
                version: version.clone(),
                percent: 0,
            });
            match download_verified_desktop_archive(
                &pending.release,
                EMBEDDED_PUBKEY,
                &current,
                &cfg,
                &self.cache_dir(),
                |percent| {
                    self.publish(UpdateStateDto::Downloading {
                        current: current.clone(),
                        version: version.clone(),
                        percent,
                    });
                },
            )
            .await
            {
                Ok(path) => {
                    pending.cached_path = Some(path.clone());
                    path
                }
                Err(err) => {
                    self.core.set_pending(Some(pending));
                    return Err(self.fail(ErrorCode::Unknown, format!("下载更新失败: {err}")));
                }
            }
        };

        let summary = self.local_hub.runtime_summary().await;
        let strategy = decide_install_strategy(&summary, protocol_version, opts);
        if let InstallStrategy::DeferUntilIdle { active_work } = strategy {
            self.core.set_pending(Some(PendingDesktopUpdate {
                release: pending.release,
                cached_path: Some(archive_path),
            }));
            self.publish(UpdateStateDto::WaitingIdle {
                current,
                version,
                active_work,
            });
            let (tx, rx) = watch::channel(false);
            if let Ok(mut guard) = self.deferred_cancel.lock() {
                *guard = Some(tx);
            }
            schedule::spawn_deferred_install_watcher(Arc::clone(self), rx);
            return Ok(());
        }

        let preserve_running_hub = matches!(strategy, InstallStrategy::PreserveRunningHub);
        self.publish(UpdateStateDto::Installing {
            current: current.clone(),
            version: version.clone(),
        });

        if let Err(err) = execute_archive_install(
            &self.local_hub,
            &self.config.app_data_dir,
            &app_bundle,
            &archive_path,
            &current,
            &version,
            preserve_running_hub,
        )
        .await
        {
            self.core.set_pending(Some(PendingDesktopUpdate {
                release: pending.release,
                cached_path: Some(archive_path),
            }));
            return Err(self.fail(ErrorCode::Unknown, err));
        }

        let _ = tokio::fs::remove_file(&archive_path).await;
        self.publish(UpdateStateDto::Ready {
            current,
            version,
            notes,
            protocol_version,
        });
        self.sink.send(HostEvent::AppRelaunch {
            app_path: app_bundle.to_string_lossy().into_owned(),
        });
        Ok(())
    }

    pub(crate) async fn check_and_prefetch_background(&self) -> bool {
        let Some(_guard) = self.core.try_lock_operation() else {
            return false;
        };
        let cfg = self.get_config().await;
        if !cfg.auto_check {
            return false;
        }
        let current = self.config.app_version.clone();
        let Ok(ProbeOutcome::Found { release, .. }) =
            check_desktop_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await
        else {
            return false;
        };
        let suppressed = load_install_record_in_dir(Some(self.config.app_data_dir.as_path()))
            .await
            .is_some_and(|rec| {
                is_version_suppressed(&rec, &current, &release.version, now_unix_ms())
            });
        if suppressed {
            self.publish(UpdateStateDto::Error {
                current,
                message: format_suppressed_message(&release.version),
            });
            return true;
        }
        let version = release.version.clone();
        let notes = release.notes.clone();
        let protocol_version = release.protocol_version;
        if self.has_ready_for(&version) {
            return true;
        }
        match download_verified_desktop_archive(
            &release,
            EMBEDDED_PUBKEY,
            &current,
            &cfg,
            &self.cache_dir(),
            |_| {},
        )
        .await
        {
            Ok(path) => {
                self.replace_pending(Some(PendingDesktopUpdate {
                    release,
                    cached_path: Some(path),
                }));
                self.publish(UpdateStateDto::Ready {
                    current,
                    version,
                    notes,
                    protocol_version,
                });
            }
            Err(err) => {
                tracing::debug!(error = %err, "后台预下载更新失败，保留可更新提示");
                self.replace_pending(Some(PendingDesktopUpdate {
                    release,
                    cached_path: None,
                }));
                self.publish(UpdateStateDto::Available {
                    current,
                    version,
                    notes,
                    protocol_version,
                });
            }
        }
        true
    }

    async fn find_verified_cache(&self, release: &VerifiedDesktopRelease) -> Option<PathBuf> {
        let safe_ver = release
            .version
            .trim_start_matches(['v', 'V'])
            .replace('+', ".");
        let path = self
            .cache_dir()
            .join(format!("MeshAgent-v{safe_ver}.app.tar.gz"));
        verify_cached_desktop_archive(&path, EMBEDDED_PUBKEY, &release.signature)
            .await
            .then_some(path)
    }

    fn has_ready_for(&self, version: &str) -> bool {
        self.core.with_pending(|p| {
            p.as_ref().is_some_and(|item| {
                is_same_version(&item.release.version, version)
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
mod tests {
    use super::*;

    fn busy_summary(
        protocol_version: Option<u16>,
        sessions: usize,
        bg: usize,
    ) -> LocalHubRuntimeSummary {
        LocalHubRuntimeSummary {
            running: true,
            pid: Some(4242),
            target: "127.0.0.1:39771".into(),
            version: Some("0.10.4".into()),
            protocol_version,
            embedded: true,
            active_sessions: sessions,
            active_bg_tasks: bg,
        }
    }

    #[test]
    fn install_strategy_preserves_busy_hub_when_protocol_matches() {
        let busy = busy_summary(Some(PROTOCOL_VERSION), 1, 1);
        assert_eq!(
            decide_install_strategy(&busy, Some(PROTOCOL_VERSION), InstallOptions::default()),
            InstallStrategy::PreserveRunningHub
        );
        // 旧版 Hub（无 protocol_version / activity.json）但前端报告有活跃会话，协议兼容时同样保留运行中 Hub。
        let legacy_busy = busy_summary(None, 0, 0);
        assert_eq!(
            decide_install_strategy(
                &legacy_busy,
                Some(PROTOCOL_VERSION),
                InstallOptions {
                    local_sessions_busy: 2,
                    ..Default::default()
                }
            ),
            InstallStrategy::PreserveRunningHub
        );
    }

    #[test]
    fn install_strategy_defers_on_protocol_mismatch_and_stops_when_idle_or_forced() {
        let busy = busy_summary(Some(PROTOCOL_VERSION), 2, 1);
        assert_eq!(
            decide_install_strategy(&busy, Some(PROTOCOL_VERSION + 1), InstallOptions::default()),
            InstallStrategy::DeferUntilIdle { active_work: 3 }
        );
        assert_eq!(
            decide_install_strategy(
                &busy,
                Some(PROTOCOL_VERSION),
                InstallOptions {
                    defer_if_busy: true,
                    ..Default::default()
                }
            ),
            InstallStrategy::DeferUntilIdle { active_work: 3 }
        );
        assert_eq!(
            decide_install_strategy(
                &busy,
                Some(PROTOCOL_VERSION + 1),
                InstallOptions {
                    force_hub_restart: true,
                    ..Default::default()
                }
            ),
            InstallStrategy::StopAndRestartHub
        );
        let idle = busy_summary(Some(PROTOCOL_VERSION), 0, 0);
        assert_eq!(
            decide_install_strategy(&idle, Some(PROTOCOL_VERSION + 1), InstallOptions::default()),
            InstallStrategy::StopAndRestartHub
        );
    }
}
