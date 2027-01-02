//! 移动端应用内更新薄适配层：支持完整 APK 更新与共享前端界面热更（免装 APK、不断前台保活与连接）。

// Android IPC 线程的栈空间有限，禁止内嵌过大的异步状态机。
#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use mesh_connector::BRIDGE_EVENT_NAME;
use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, SetUpdateConfigInput, UPDATES_CACHE_DIR, UiCheckRequest,
    UiPlatform, UpdateErrorReason, UpdateKind, UpdateStateDto, UpdateTarget, UpdaterConfig,
    UpdaterCore, VerifiedAndroidRelease, VerifiedUiRelease, apply_config_in_dir,
    check_android_update, check_native_then_ui, cleanup_stale_apks, download_verified_apk,
    github_repo, is_same_version, load_config_in_dir, verify_cached_apk, verify_cached_ui_bundle,
};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::ui_bundle::{ActiveMobileUiBundle, MobileUiInstallCtx, install_mobile_ui_bundle};

const MANUAL_UPDATE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

fn updater_busy_error() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::RateLimited, "正在执行其他更新操作，请稍候重试")
}

fn update_cache_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join(UPDATES_CACHE_DIR))
}

pub(crate) async fn load_update_config(app: &AppHandle) -> UpdaterConfig {
    let dir = app.path().app_data_dir().ok();
    load_config_in_dir(dir.as_deref()).await
}

pub(crate) fn publish_update_state<T>(
    app: &AppHandle,
    state: &UpdaterCore<T>,
    next: UpdateStateDto,
) -> UpdateStateDto {
    state.publish(next, |event| {
        let _ = app.emit(BRIDGE_EVENT_NAME, event);
    })
}

pub(crate) fn publish_update_error<T>(
    app: &AppHandle,
    state: &UpdaterCore<T>,
    current: String,
    code: ErrorCode,
    reason: UpdateErrorReason,
    target: UpdateTarget,
    message: String,
) -> ErrorPayload {
    let message = state.publish_error(current, reason, Some(target), message, |event| {
        let _ = app.emit(BRIDGE_EVENT_NAME, event);
    });
    ErrorPayload::new(code, message)
}

/// 移动端待安装更新目标：完整 Android APK 或 5MB 共享前端热更包。
#[derive(Debug, Clone)]
pub enum PendingMobileRelease {
    Native(VerifiedAndroidRelease),
    Ui(VerifiedUiRelease),
}

impl PendingMobileRelease {
    fn version(&self) -> &str {
        match self {
            Self::Native(r) => &r.version,
            Self::Ui(r) => &r.version,
        }
    }

    fn notes(&self) -> Option<String> {
        match self {
            Self::Native(r) => r.notes.clone(),
            Self::Ui(r) => r.notes.clone(),
        }
    }

    fn sha256(&self) -> &str {
        match self {
            Self::Native(r) => &r.sha256,
            Self::Ui(r) => &r.sha256,
        }
    }

    fn update_kind(&self) -> UpdateKind {
        match self {
            Self::Native(_) => UpdateKind::Native,
            Self::Ui(_) => UpdateKind::Ui,
        }
    }

    /// 移动端清单不向前端提供协议版本，与可更新状态一致。
    pub(crate) fn target(&self) -> UpdateTarget {
        UpdateTarget {
            version: self.version().to_owned(),
            protocol_version: None,
            update_kind: self.update_kind(),
        }
    }
}

/// 待安装的已验签移动端更新及其本地已校验缓存路径。
#[derive(Debug, Clone)]
pub struct PendingMobileUpdate {
    pub release: PendingMobileRelease,
    pub cached_path: Option<PathBuf>,
}

/// 移动端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<PendingMobileUpdate>;

fn pending_display_state(current: String, item: &PendingMobileUpdate) -> UpdateStateDto {
    let version = item.release.version().to_owned();
    let notes = item.release.notes();
    let update_kind = Some(item.release.update_kind());
    if item.cached_path.as_ref().is_some_and(|p| p.is_file()) {
        UpdateStateDto::Ready {
            current,
            version,
            notes,
            protocol_version: None,
            update_kind,
        }
    } else {
        UpdateStateDto::Available {
            current,
            version,
            notes,
            protocol_version: None,
            update_kind,
        }
    }
}

async fn apply_check_outcome(
    state: &UpdaterState,
    current: String,
    outcome: Result<ProbeOutcome<PendingMobileRelease>, String>,
    dest_dir: Option<&Path>,
) -> UpdateStateDto {
    match outcome {
        Ok(ProbeOutcome::Found { release, .. }) => {
            let candidate = state.with_pending(|p| {
                p.filter(|prev| {
                    prev.release.update_kind() == release.update_kind()
                        && is_same_version(prev.release.version(), release.version())
                        && prev.release.sha256() == release.sha256()
                })
                .and_then(|prev| prev.cached_path.clone())
            });
            let cached_path = match (candidate, dest_dir) {
                (Some(path), Some(dir)) => {
                    let ok = match &release {
                        PendingMobileRelease::Native(r) => {
                            verify_cached_apk(&path, dir, &r.sha256, r.size).await
                        }
                        PendingMobileRelease::Ui(r) => {
                            verify_cached_ui_bundle(&path, dir, &r.sha256, r.size).await
                        }
                    };
                    ok.then_some(path)
                }
                _ => None,
            };
            let next_pending = PendingMobileUpdate {
                release,
                cached_path,
            };
            let dto = pending_display_state(current, &next_pending);
            state.set_pending(Some(next_pending));
            dto
        }
        Ok(ProbeOutcome::UpToDate { official_error }) => {
            if let Some(message) = official_error {
                return state
                    .with_pending(|p| p.map(|item| pending_display_state(current.clone(), item)))
                    .unwrap_or(UpdateStateDto::Error {
                        current,
                        message,
                        reason: UpdateErrorReason::Check,
                        target: None,
                    });
            }
            state.set_pending(None);
            UpdateStateDto::UpToDate { current }
        }
        Err(message) => UpdateStateDto::Error {
            current,
            message,
            reason: UpdateErrorReason::Check,
            target: None,
        },
    }
}

pub(crate) fn mobile_app_version(app: &AppHandle) -> String {
    let pkg = app.package_info().version.to_string();
    resolve_effective_version(pkg, option_env!("MESHAGENT_BUILD_VERSION"))
}

fn resolve_effective_version(pkg_version: String, workspace_version: Option<&str>) -> String {
    if pkg_version != "0.1.0" {
        return pkg_version;
    }
    workspace_version
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .unwrap_or(pkg_version)
}

fn mobile_effective_version(app: &AppHandle, ui_bundle: &ActiveMobileUiBundle) -> String {
    ui_bundle.effective_version(&mobile_app_version(app))
}

#[tauri::command]
pub fn mesh_update_state(
    app: AppHandle,
    state: State<'_, UpdaterState>,
    ui_bundle: State<'_, ActiveMobileUiBundle>,
) -> UpdateStateDto {
    let native_ver = mobile_app_version(&app);
    if let Ok(data_dir) = app.path().app_data_dir() {
        ui_bundle.confirm_ready(&data_dir, &native_ver);
    }
    state.snapshot(&ui_bundle.effective_version(&native_ver))
}

#[tauri::command]
pub async fn mesh_update_config(app: AppHandle) -> UpdaterConfig {
    load_update_config(&app).await
}

#[tauri::command]
pub async fn mesh_set_update_config(
    app: AppHandle,
    input: SetUpdateConfigInput,
) -> Result<UpdaterConfig, ErrorPayload> {
    let dir = app.path().app_data_dir().ok();
    apply_config_in_dir(dir.as_deref(), input)
        .await
        .map_err(|err| {
            err.into_coded(
                ErrorCode::InvalidInput,
                ErrorCode::Storage,
                ErrorPayload::new,
            )
        })
}

/// 启动时异步清理过期的 `.part` 与旧版 APK 缓存。
pub fn spawn_startup_cleanup(app: AppHandle) {
    let current = mobile_app_version(&app);
    let Some(dir) = update_cache_dir(&app) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        cleanup_stale_apks(&dir, &current).await;
    });
}

async fn probe_mobile_update(
    native_ver: &str,
    effective_ver: &str,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<PendingMobileRelease>, String> {
    let ui_req = UiCheckRequest {
        repo: github_repo(),
        pubkey_base64: EMBEDDED_PUBKEY,
        platform: UiPlatform::Android,
        native_version: native_ver,
        effective_version: effective_ver,
        protocol_version: PROTOCOL_VERSION,
    };
    check_native_then_ui(
        check_android_update(github_repo(), EMBEDDED_PUBKEY, native_ver, cfg),
        ui_req,
        cfg,
        PendingMobileRelease::Native,
        PendingMobileRelease::Ui,
    )
    .await
}

/// 启动检查是否该跳过：已经提示或正在处理某个版本时不重查。
fn has_pending_update(state: &UpdateStateDto) -> bool {
    matches!(
        state,
        UpdateStateDto::Available { .. }
            | UpdateStateDto::Downloading { .. }
            | UpdateStateDto::Ready { .. }
            | UpdateStateDto::WaitingIdle { .. }
            | UpdateStateDto::Installing { .. }
    )
}

/// 启动检查（与桌面端一致）：受自动检查开关控制，只在发现新版本时提示，失败和已最新不打扰。
pub fn spawn_startup_check(app: AppHandle) {
    // 应用内更新只支持 Android。
    if !cfg!(target_os = "android") {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let state = app.state::<UpdaterState>();
        let cfg = load_update_config(&app).await;
        let native_ver = mobile_app_version(&app);
        let ui_bundle = app.state::<ActiveMobileUiBundle>();
        let current = mobile_effective_version(&app, &ui_bundle);
        if !cfg.auto_check || has_pending_update(&state.snapshot(&current)) {
            return;
        }
        // 联网检查不占操作锁，避免挡住用户手动检查；写结果前再确认没人抢先。
        let outcome = probe_mobile_update(&native_ver, &current, &cfg).await;
        if !matches!(outcome, Ok(ProbeOutcome::Found { .. })) {
            return;
        }
        let Some(_guard) = state.try_lock_operation() else {
            return;
        };
        if mobile_effective_version(&app, &ui_bundle) != current
            || has_pending_update(&state.snapshot(&current))
        {
            return;
        }
        let dest_dir = update_cache_dir(&app);
        let next = apply_check_outcome(&state, current, outcome, dest_dir.as_deref()).await;
        publish_update_state(&app, &state, next);
    });
}

#[tauri::command]
pub async fn mesh_update_check(
    app: AppHandle,
    state: State<'_, UpdaterState>,
    ui_bundle: State<'_, ActiveMobileUiBundle>,
) -> Result<UpdateStateDto, ErrorPayload> {
    let native_ver = mobile_app_version(&app);
    let effective_ver = mobile_effective_version(&app, &ui_bundle);
    let Some(_guard) = state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
    else {
        return Err(updater_busy_error());
    };
    publish_update_state(
        &app,
        &state,
        UpdateStateDto::Checking {
            current: effective_ver.clone(),
        },
    );

    let cfg = load_update_config(&app).await;
    let outcome = probe_mobile_update(&native_ver, &effective_ver, &cfg).await;
    let dest_dir = update_cache_dir(&app);
    let next = apply_check_outcome(&state, effective_ver, outcome, dest_dir.as_deref()).await;
    Ok(publish_update_state(&app, &state, next))
}

/// 安装已发现的移动端更新：前端热更包直接原子解包并重载 WebView（返回 `None`）；APK 包下载落盘后交系统安装器。
#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
    ui_bundle: State<'_, ActiveMobileUiBundle>,
) -> Result<Option<String>, ErrorPayload> {
    let Some(_guard) = state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
    else {
        return Err(updater_busy_error());
    };
    let native_ver = mobile_app_version(&app);
    let current = mobile_effective_version(&app, &ui_bundle);
    let Some(mut pending) = state.take_pending() else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let Some(dest_dir) = update_cache_dir(&app) else {
        let target = pending.release.target();
        state.set_pending(Some(pending));
        return Err(publish_update_error(
            &app,
            &state,
            current,
            ErrorCode::Storage,
            UpdateErrorReason::Download,
            target,
            "无法定位更新缓存目录".into(),
        ));
    };

    match pending.release.clone() {
        PendingMobileRelease::Ui(ui_release) => {
            let ctx = MobileUiInstallCtx {
                app: &app,
                state: &state,
                ui_bundle: &ui_bundle,
                native_ver: &native_ver,
                dest_dir: &dest_dir,
            };
            install_mobile_ui_bundle(ctx, current, pending, ui_release).await?;
            Ok(None)
        }
        PendingMobileRelease::Native(apk_release) => {
            install_mobile_apk(
                &app,
                &state,
                &native_ver,
                current,
                &dest_dir,
                &mut pending,
                apk_release,
            )
            .await
        }
    }
}

async fn install_mobile_apk(
    app: &AppHandle,
    state: &UpdaterState,
    native_ver: &str,
    current: String,
    dest_dir: &Path,
    pending: &mut PendingMobileUpdate,
    apk_release: VerifiedAndroidRelease,
) -> Result<Option<String>, ErrorPayload> {
    if let Some(cached) = pending.cached_path.clone()
        && verify_cached_apk(&cached, dest_dir, &apk_release.sha256, apk_release.size).await
        && let Some(path_str) = non_empty_path_str(&cached)
    {
        let next = pending_display_state(current, pending);
        state.set_pending(Some(pending.clone()));
        publish_update_state(app, state, next);
        return Ok(Some(path_str));
    }
    pending.cached_path = None;

    let version = apk_release.version.clone();
    let cfg = load_update_config(app).await;
    let downloaded = download_verified_apk(&apk_release, native_ver, &cfg, dest_dir, |percent| {
        publish_update_state(
            app,
            state,
            UpdateStateDto::Downloading {
                current: current.clone(),
                version: version.clone(),
                percent,
                update_kind: Some(UpdateKind::Native),
            },
        );
    })
    .await;

    let path = match downloaded {
        Ok(path) => path,
        Err(message) => {
            state.set_pending(Some(pending.clone()));
            return Err(publish_update_error(
                app,
                state,
                current,
                ErrorCode::Transport,
                UpdateErrorReason::Download,
                pending.release.target(),
                message,
            ));
        }
    };

    let Some(path_str) = non_empty_path_str(&path) else {
        state.set_pending(Some(pending.clone()));
        return Err(publish_update_error(
            app,
            state,
            current,
            ErrorCode::Storage,
            UpdateErrorReason::Download,
            pending.release.target(),
            "下载的安装包路径无效".into(),
        ));
    };

    pending.cached_path = Some(path);
    let next = pending_display_state(current, pending);
    state.set_pending(Some(pending.clone()));
    publish_update_state(app, state, next);
    Ok(Some(path_str))
}

fn non_empty_path_str(path: &Path) -> Option<String> {
    path.to_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release(version: &str, sha256: &str, size: u64) -> PendingMobileRelease {
        PendingMobileRelease::Native(VerifiedAndroidRelease {
            version: version.into(),
            url: "https://github.com/wendadawen/MeshAgent/releases/download/v1.0.0/app.apk"
                .parse()
                .expect("url"),
            sha256: sha256.into(),
            size,
            notes: Some("更新说明".into()),
            winning_prefix: None,
        })
    }

    fn sample_ui_release(version: &str, sha256: &str, size: u64) -> PendingMobileRelease {
        PendingMobileRelease::Ui(VerifiedUiRelease {
            version: version.into(),
            min_native_version: "1.0.0".into(),
            protocol_version: PROTOCOL_VERSION,
            url: "https://github.com/wendadawen/MeshAgent/releases/download/v1.0.1/ui.tar.gz"
                .parse()
                .expect("url"),
            sha256: sha256.into(),
            size,
            notes: None,
            winning_prefix: None,
        })
    }

    #[tokio::test]
    async fn check_error_and_ui_official_error_preserve_verified_pending_updates() {
        let dir = std::env::temp_dir().join(format!("mesh-mobile-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let apk = dir.join("app.apk");
        let bytes = b"apk-bytes";
        std::fs::write(&apk, bytes).expect("write apk");
        let real_sha = "1e10ba560383b17472b4cf72fef8f9e76c66815a3e6ae8c5a9b0c5e696b0bdf8";

        let state = UpdaterState::default();
        let release = sample_release("1.2.0", real_sha, bytes.len() as u64);
        state.set_pending(Some(PendingMobileUpdate {
            release,
            cached_path: Some(apk.clone()),
        }));

        let err_dto =
            apply_check_outcome(&state, "1.0.0".into(), Err("网络不可达".into()), Some(&dir)).await;
        assert!(matches!(err_dto, UpdateStateDto::Error { .. }));
        assert!(state.with_pending(|p| p.is_some_and(|u| u.cached_path.as_deref() == Some(&apk))));

        let mirror_dto = apply_check_outcome(
            &state,
            "1.0.0".into(),
            Ok(ProbeOutcome::UpToDate {
                official_error: Some("timeout".into()),
            }),
            Some(&dir),
        )
        .await;
        assert!(matches!(mirror_dto, UpdateStateDto::Ready { .. }));

        // UI 检查返回 official_error 或 Err 时不得清空已有待装 UI 缓存。
        let ui_rel = sample_ui_release("1.0.1", real_sha, bytes.len() as u64);
        state.set_pending(Some(PendingMobileUpdate {
            release: ui_rel,
            cached_path: Some(apk.clone()),
        }));
        let merged_ui_warn = Ok(mesh_updater::merge_ui_check_outcome(
            None,
            Ok(ProbeOutcome::UpToDate {
                official_error: Some("ui-timeout".into()),
            }),
            PendingMobileRelease::Ui,
        ));
        let ui_warn_dto =
            apply_check_outcome(&state, "1.0.0".into(), merged_ui_warn, Some(&dir)).await;
        assert!(matches!(ui_warn_dto, UpdateStateDto::Ready { .. }));
        assert!(state.with_pending(|p| p.is_some()));

        let merged_ui_err = Ok(mesh_updater::merge_ui_check_outcome(
            None,
            Err("ui-net-err".into()),
            PendingMobileRelease::Ui,
        ));
        let ui_err_dto =
            apply_check_outcome(&state, "1.0.0".into(), merged_ui_err, Some(&dir)).await;
        assert!(matches!(ui_err_dto, UpdateStateDto::Ready { .. }));
        assert!(state.with_pending(|p| p.is_some()));

        // 无待装项也必须报告检查失败。
        assert!(matches!(
            mesh_updater::merge_ui_check_outcome(
                None,
                Err("ui-net-err".into()),
                PendingMobileRelease::Ui,
            ),
            ProbeOutcome::UpToDate {
                official_error: Some(_)
            }
        ));
        let failed = apply_check_outcome(
            &UpdaterState::default(),
            "1.2.0".into(),
            Ok(ProbeOutcome::UpToDate {
                official_error: Some("timeout".into()),
            }),
            None,
        )
        .await;
        assert!(matches!(failed, UpdateStateDto::Error { .. }));

        let up_to_date = apply_check_outcome(
            &state,
            "1.2.0".into(),
            Ok(ProbeOutcome::UpToDate {
                official_error: None,
            }),
            Some(&dir),
        )
        .await;
        assert!(matches!(up_to_date, UpdateStateDto::UpToDate { .. }));
        assert!(state.with_pending(|p| p.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_version_prefers_explicit_pkg_and_falls_back_to_workspace_meta() {
        assert_eq!(
            resolve_effective_version("0.1.0".into(), Some("0.10.8")),
            "0.10.8"
        );
        assert_eq!(
            resolve_effective_version("1.2.3".into(), Some("0.10.8")),
            "1.2.3"
        );
        assert_eq!(resolve_effective_version("0.1.0".into(), None), "0.1.0");
    }
}
