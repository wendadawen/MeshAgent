//! 桌面端共享前端热更协调层：优先检查原生包，再检查 `ui-latest.json` 前端热更包并执行免重启热切换。

use std::path::PathBuf;

use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, ResolvedUiBundle, UiCheckRequest, UiPlatform, UpdateErrorReason,
    UpdateKind, UpdateStateDto, UpdateTarget, UpdaterConfig, VerifiedDesktopRelease,
    VerifiedUiRelease, check_desktop_update, check_native_then_ui, cleanup_stale_ui_bundles,
    clear_active_ui_bundle, confirm_active_ui_bundle, download_verified_desktop_archive,
    download_verified_ui_bundle, github_repo, install_ui_bundle_from_archive,
    load_active_ui_bundle, verify_cached_desktop_archive, verify_cached_ui_bundle,
};
use serde::Serialize;

use crate::commands::HostEvent;

use super::{PendingDesktopUpdate, UpdaterManager};

/// 桌面端待安装目标：完整原生包（含桌面壳/后端）或 5MB 共享前端热更包。
#[derive(Debug, Clone)]
pub(crate) enum PendingDesktopRelease {
    Native(VerifiedDesktopRelease),
    Ui(VerifiedUiRelease),
}

impl PendingDesktopRelease {
    pub(crate) fn version(&self) -> &str {
        match self {
            Self::Native(r) => &r.version,
            Self::Ui(r) => &r.version,
        }
    }

    pub(crate) fn notes(&self) -> Option<String> {
        match self {
            Self::Native(r) => r.notes.clone(),
            Self::Ui(r) => r.notes.clone(),
        }
    }

    pub(crate) fn protocol_version(&self) -> Option<u16> {
        match self {
            Self::Native(r) => r.protocol_version,
            Self::Ui(r) => Some(r.protocol_version),
        }
    }

    pub(crate) fn update_kind(&self) -> UpdateKind {
        match self {
            Self::Native(_) => UpdateKind::Native,
            Self::Ui(_) => UpdateKind::Ui,
        }
    }

    pub(crate) fn target(&self) -> UpdateTarget {
        UpdateTarget {
            version: self.version().to_owned(),
            protocol_version: self.protocol_version(),
            update_kind: self.update_kind(),
        }
    }
}

pub(super) async fn download_pending_release<F>(
    release: &PendingDesktopRelease,
    native_version: &str,
    effective_version: &str,
    cfg: &UpdaterConfig,
    cache_dir: &std::path::Path,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    match release {
        PendingDesktopRelease::Native(r) => {
            download_verified_desktop_archive(
                r,
                EMBEDDED_PUBKEY,
                native_version,
                cfg,
                cache_dir,
                on_progress,
            )
            .await
        }
        PendingDesktopRelease::Ui(r) => {
            download_verified_ui_bundle(r, effective_version, cfg, cache_dir, on_progress).await
        }
    }
}

pub(super) async fn verify_pending_cached(
    release: &PendingDesktopRelease,
    path: &std::path::Path,
    cache_dir: &std::path::Path,
) -> bool {
    match release {
        PendingDesktopRelease::Native(r) => {
            verify_cached_desktop_archive(path, EMBEDDED_PUBKEY, &r.signature, r.size).await
        }
        PendingDesktopRelease::Ui(r) => {
            verify_cached_ui_bundle(path, cache_dir, &r.sha256, r.size).await
        }
    }
}

/// Electron 启动期由 Rust 单一真源解析返回的初始热更前端目录描述。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InitialUiBundleDto {
    pub dir: String,
    pub version: String,
    pub confirmed: bool,
}

impl UpdaterManager {
    /// 启动期按 Rust 单一真源校验 `protocol_version` / SemVer / `boot_attempts` 并递增未确认启动计数。
    pub fn resolve_initial_ui(&self) -> Option<InitialUiBundleDto> {
        let resolved = load_active_ui_bundle(
            &self.config.app_data_dir,
            &self.config.app_version,
            PROTOCOL_VERSION,
            true,
        );
        resolved.as_ref().map(|b| InitialUiBundleDto {
            dir: b.dir.to_string_lossy().into_owned(),
            version: b.version.clone(),
            confirmed: b.confirmed,
        })
    }

    /// 解析只提供候选，主进程选定本次加载的目录后才切换生效版本。
    pub fn select_ui(&self, bundle: Option<ResolvedUiBundle>) {
        if let Ok(mut active) = self.active_ui.lock() {
            *active = bundle;
        }
    }

    /// 渲染进程崩溃或首屏确认看门狗超时时，同步清理磁盘 `active.json` 与内存 `active_ui` 回落内置前端。
    pub fn rollback_unconfirmed_ui(&self) -> bool {
        let Ok(mut guard) = self.active_ui.lock() else {
            return false;
        };
        let Some(active) = guard.as_ref() else {
            return false;
        };
        if active.confirmed {
            return false;
        }
        clear_active_ui_bundle(&self.config.app_data_dir);
        *guard = None;
        true
    }

    /// 返回对外展示与前端热更比较用的生效版本号（已激活前端热更时为其版本，否则为原生壳版本）。
    pub fn effective_version(&self) -> String {
        self.active_ui
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.version.clone()))
            .unwrap_or_else(|| self.config.app_version.clone())
    }

    pub fn confirm_ui_ready(&self, version: &str) -> bool {
        let Some(_operation) = self.core.try_lock_operation() else {
            return false;
        };
        let Ok(mut guard) = self.active_ui.lock() else {
            return false;
        };
        let Some(active) = guard.as_mut().filter(|b| b.version == version) else {
            return false;
        };
        active.confirmed = active.confirmed
            || confirm_active_ui_bundle(
                &self.config.app_data_dir,
                &self.config.app_version,
                PROTOCOL_VERSION,
            );
        active.confirmed
    }

    /// 启动时后台清理过时前端热更目录。
    pub(super) fn spawn_ui_bundle_cleanup(&self) {
        let data_dir = self.config.app_data_dir.clone();
        let native_ver = self.config.app_version.clone();
        tokio::task::spawn_blocking(move || {
            cleanup_stale_ui_bundles(&data_dir, &native_ver, PROTOCOL_VERSION);
        });
    }

    /// 优先检查原生桌面更新（基于 `app_version`）；若原生已是最新，再检查共享前端热更包（基于 `effective_version`）。
    pub(super) async fn check_desktop_or_ui(
        &self,
        cfg: &UpdaterConfig,
    ) -> Result<ProbeOutcome<PendingDesktopRelease>, String> {
        let native_ver = self.config.app_version.clone();
        let effective = self.effective_version();
        let ui_req = UiCheckRequest {
            repo: github_repo(),
            pubkey_base64: EMBEDDED_PUBKEY,
            platform: UiPlatform::Desktop,
            native_version: &native_ver,
            effective_version: &effective,
            protocol_version: PROTOCOL_VERSION,
        };
        check_native_then_ui(
            check_desktop_update(github_repo(), EMBEDDED_PUBKEY, &native_ver, cfg),
            ui_req,
            cfg,
            PendingDesktopRelease::Native,
            PendingDesktopRelease::Ui,
        )
        .await
    }

    pub(super) async fn find_verified_pending_cache(
        &self,
        release: &PendingDesktopRelease,
    ) -> Option<PathBuf> {
        let safe_ver = release
            .version()
            .trim_start_matches(['v', 'V'])
            .replace('+', ".");
        let cache_dir = self.cache_dir();
        let path = match release {
            PendingDesktopRelease::Native(_) => {
                cache_dir.join(format!("MeshAgent-v{safe_ver}.app.tar.gz"))
            }
            PendingDesktopRelease::Ui(_) => {
                cache_dir.join(format!("MeshAgent-ui-v{safe_ver}.tar.gz"))
            }
        };
        verify_pending_cached(release, &path, &cache_dir)
            .await
            .then_some(path)
    }

    /// 执行共享前端热更：下载验签 5MB 归档 -> 原子解包至 `app_data_dir/ui-bundles` -> 通知 Electron 瞬时重载界面（零停服）。
    pub(super) async fn install_ui_hot_update(
        &self,
        current: String,
        mut pending: PendingDesktopUpdate,
        ui_release: VerifiedUiRelease,
    ) -> Result<(), ErrorPayload> {
        let version = ui_release.version.clone();
        let target = Some(pending.release.target());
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

        self.publish(UpdateStateDto::Installing {
            current: current.clone(),
            version: version.clone(),
            update_kind: Some(UpdateKind::Ui),
        });

        let data_dir = self.config.app_data_dir.clone();
        let native_ver = self.config.app_version.clone();
        let archive_clone = archive_path.clone();
        let release_clone = ui_release.clone();
        let installed: ResolvedUiBundle = match tokio::task::spawn_blocking(move || {
            install_ui_bundle_from_archive(&data_dir, &archive_clone, &release_clone, &native_ver)
        })
        .await
        {
            Ok(Ok(bundle)) => bundle,
            Ok(Err(err)) => {
                self.core.set_pending(Some(pending));
                return Err(self.fail(ErrorCode::Unknown, UpdateErrorReason::Install, target, err));
            }
            Err(err) => {
                self.core.set_pending(Some(pending));
                return Err(self.fail(
                    ErrorCode::Unknown,
                    UpdateErrorReason::Install,
                    target,
                    format!("解包前端热更任务异常: {err}"),
                ));
            }
        };

        let _ = tokio::fs::remove_file(&archive_path).await;
        self.select_ui(None);
        let reload_dir = installed.dir.to_string_lossy().into_owned();
        self.publish(UpdateStateDto::UpToDate {
            current: version.clone(),
        });
        self.sink.send(HostEvent::UiReload {
            ui_dist_dir: reload_dir,
            version,
        });
        Ok(())
    }
}
