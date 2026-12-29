//! 移动端应用内更新薄适配层：状态机、操作互斥锁、配置读写与验签下载均复用 `mesh-updater`，
//! 下载完成后将本地安全 APK 路径交给 Kotlin 极简安装器核验证书并调起系统安装。

// Android IPC 线程的栈空间有限，禁止内嵌过大的异步状态机。
#![deny(clippy::large_futures)]

use std::path::PathBuf;

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, UpdateStateDto, UpdaterCore, VerifiedAndroidRelease,
    check_android_update, cleanup_stale_apks, download_verified_apk, github_repo, is_same_version,
    verify_cached_apk,
};
use tauri::{AppHandle, State};

use crate::tauri_shared::{
    MANUAL_UPDATE_LOCK_TIMEOUT, app_version, load_update_config, publish_update_error,
    publish_update_state, update_cache_dir, updater_busy_error,
};

/// 待安装的已验签 Android 更新及其本地已校验 APK 路径。
/// 下载完成后保留 `cached_apk`，使 Activity 重建或 WebView 重载后仍可直接唤起系统安装器。
#[derive(Debug, Clone)]
pub struct PendingAndroidUpdate {
    pub release: VerifiedAndroidRelease,
    pub cached_apk: Option<PathBuf>,
}

/// 移动端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<PendingAndroidUpdate>;

fn publish(app: &AppHandle, state: &UpdaterState, next: UpdateStateDto) -> UpdateStateDto {
    publish_update_state(app, state, next)
}

fn pending_display_state(current: String, item: &PendingAndroidUpdate) -> UpdateStateDto {
    let version = item.release.version.clone();
    let notes = item.release.notes.clone();
    if item.cached_apk.as_ref().is_some_and(|p| p.is_file()) {
        UpdateStateDto::Ready {
            current,
            version,
            notes,
            protocol_version: None,
        }
    } else {
        UpdateStateDto::Available {
            current,
            version,
            notes,
            protocol_version: None,
        }
    }
}

async fn apply_check_outcome(
    state: &UpdaterState,
    current: String,
    outcome: Result<ProbeOutcome<VerifiedAndroidRelease>, String>,
    dest_dir: Option<&std::path::Path>,
) -> UpdateStateDto {
    match outcome {
        Ok(ProbeOutcome::Found { release, .. }) => {
            let candidate = state.with_pending(|p| {
                p.filter(|prev| {
                    is_same_version(&prev.release.version, &release.version)
                        && prev.release.sha256 == release.sha256
                })
                .and_then(|prev| prev.cached_apk.clone())
            });
            let cached_apk = match (candidate, dest_dir) {
                (Some(path), Some(dir))
                    if verify_cached_apk(&path, dir, &release.sha256, release.size).await =>
                {
                    Some(path)
                }
                _ => None,
            };
            let next_pending = PendingAndroidUpdate {
                release,
                cached_apk,
            };
            let dto = pending_display_state(current, &next_pending);
            state.set_pending(Some(next_pending));
            dto
        }
        Ok(ProbeOutcome::UpToDate { official_error }) => {
            // 若仅镜像返回无更新且官方源探测失败，保留已验签的待安装版本及缓存路径。
            if official_error.is_some()
                && let Some(dto) = state
                    .with_pending(|p| p.map(|item| pending_display_state(current.clone(), item)))
            {
                return dto;
            }
            state.set_pending(None);
            UpdateStateDto::UpToDate { current }
        }
        Err(message) => {
            // 网络或检查报错时绝不抹除已验签的 pending 与已下载 APK 路径，离线仍可继续安装。
            UpdateStateDto::Error { current, message }
        }
    }
}

crate::tauri_shared::define_shared_updater_commands!(UpdaterState, mobile_app_version);

fn mobile_app_version(app: &AppHandle) -> String {
    let pkg = app_version(app);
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

#[tauri::command]
pub async fn mesh_update_check(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<UpdateStateDto, ErrorPayload> {
    let current = mobile_app_version(&app);
    let Some(_guard) = state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
    else {
        return Err(updater_busy_error());
    };
    publish(
        &app,
        &state,
        UpdateStateDto::Checking {
            current: current.clone(),
        },
    );

    let cfg = load_update_config(&app).await;
    let outcome = check_android_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await;
    let dest_dir = update_cache_dir(&app);
    let next = apply_check_outcome(&state, current, outcome, dest_dir.as_deref()).await;
    Ok(publish(&app, &state, next))
}

/// 下载并校验已发现的 Android APK（若已有有效本地缓存则直接复用）；
/// 成功后保留 `cached_apk` 与 `Ready` 状态，使 Activity 重建/WebView 重载后仍可直接唤起系统安装器。
#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<Option<String>, ErrorPayload> {
    let Some(_guard) = state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
    else {
        return Err(updater_busy_error());
    };
    let current = mobile_app_version(&app);
    let Some(mut pending) = state.take_pending() else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let Some(dest_dir) = update_cache_dir(&app) else {
        state.set_pending(Some(pending));
        return Err(publish_update_error(
            &app,
            &state,
            current,
            ErrorCode::Storage,
            "无法定位更新缓存目录".into(),
        ));
    };

    if let Some(cached) = pending.cached_apk.clone()
        && verify_cached_apk(
            &cached,
            &dest_dir,
            &pending.release.sha256,
            pending.release.size,
        )
        .await
        && let Some(path_str) = cached
            .to_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    {
        let next = pending_display_state(current, &pending);
        state.set_pending(Some(pending));
        publish(&app, &state, next);
        return Ok(Some(path_str));
    }
    pending.cached_apk = None;

    let version = pending.release.version.clone();
    let cfg = load_update_config(&app).await;
    let downloaded =
        download_verified_apk(&pending.release, &current, &cfg, &dest_dir, |percent| {
            publish(
                &app,
                &state,
                UpdateStateDto::Downloading {
                    current: current.clone(),
                    version: version.clone(),
                    percent,
                },
            );
        })
        .await;

    let path = match downloaded {
        Ok(path) => path,
        Err(message) => {
            state.set_pending(Some(pending));
            return Err(publish_update_error(
                &app,
                &state,
                current,
                ErrorCode::Transport,
                message,
            ));
        }
    };

    let Some(path_str) = path
        .to_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        state.set_pending(Some(pending));
        return Err(publish_update_error(
            &app,
            &state,
            current,
            ErrorCode::Storage,
            "下载的安装包路径无效".into(),
        ));
    };

    // 保留 pending 与本地 APK 路径并进入 Ready 状态：取消安装或 Activity/WebView 重建后可直接重试免重下。
    pending.cached_apk = Some(path);
    let next = pending_display_state(current, &pending);
    state.set_pending(Some(pending));
    publish(&app, &state, next);
    Ok(Some(path_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release(version: &str, sha256: &str, size: u64) -> VerifiedAndroidRelease {
        VerifiedAndroidRelease {
            version: version.into(),
            url: "https://github.com/wendadawen/MeshAgent/releases/download/v1.0.0/app.apk"
                .parse()
                .expect("url"),
            sha256: sha256.into(),
            size,
            notes: Some("更新说明".into()),
            winning_prefix: None,
        }
    }

    #[tokio::test]
    async fn check_error_preserves_verified_pending_and_cached_apk() {
        let dir = std::env::temp_dir().join(format!("mesh-mobile-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let apk = dir.join("app.apk");
        let bytes = b"apk-bytes";
        std::fs::write(&apk, bytes).expect("write apk");
        // b"apk-bytes" 的真实 SHA-256 摘要，验证流式校验与 size == 0 复用。
        let real_sha = "1e10ba560383b17472b4cf72fef8f9e76c66815a3e6ae8c5a9b0c5e696b0bdf8";

        let state = UpdaterState::default();
        let release = sample_release("1.2.0", real_sha, bytes.len() as u64);
        state.set_pending(Some(PendingAndroidUpdate {
            release: release.clone(),
            cached_apk: Some(apk.clone()),
        }));

        // 网络失败检查不得抹除已验签 pending 与本地 APK 路径。
        let err_dto =
            apply_check_outcome(&state, "1.0.0".into(), Err("网络不可达".into()), Some(&dir)).await;
        assert!(matches!(err_dto, UpdateStateDto::Error { .. }));
        assert!(state.with_pending(|p| p.is_some_and(|u| u.cached_apk.as_deref() == Some(&apk))));

        // 镜像返回无更新且官方源探测失败时，应保留已缓存 APK 并恢复 Ready。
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

        // 再次发现同一版本且摘要一致（含 size == 0）时，保留有效 cached_apk；摘要不符或删除则降级回 Available。
        let zero_size_rel = sample_release("1.2.0", real_sha, 0);
        let found_zero = apply_check_outcome(
            &state,
            "1.0.0".into(),
            Ok(ProbeOutcome::Found {
                release: zero_size_rel,
                winning_prefix: None,
            }),
            Some(&dir),
        )
        .await;
        assert!(matches!(found_zero, UpdateStateDto::Ready { .. }));
        assert!(verify_cached_apk(&apk, &dir, real_sha, 9).await);
        assert!(verify_cached_apk(&apk, &dir, real_sha, 0).await);
        assert!(!verify_cached_apk(&apk, &dir, real_sha, 10).await);

        let bad_sha = sample_release("1.2.0", &"0".repeat(64), 9);
        let bad_dto = apply_check_outcome(
            &state,
            "1.0.0".into(),
            Ok(ProbeOutcome::Found {
                release: bad_sha,
                winning_prefix: None,
            }),
            Some(&dir),
        )
        .await;
        assert!(matches!(bad_dto, UpdateStateDto::Available { .. }));

        state.set_pending(Some(PendingAndroidUpdate {
            release: release.clone(),
            cached_apk: Some(apk.clone()),
        }));
        std::fs::remove_file(&apk).expect("remove apk");
        let gone_dto = apply_check_outcome(
            &state,
            "1.0.0".into(),
            Ok(ProbeOutcome::Found {
                release,
                winning_prefix: None,
            }),
            Some(&dir),
        )
        .await;
        assert!(matches!(gone_dto, UpdateStateDto::Available { .. }));
        assert!(state.with_pending(|p| p.is_some_and(|u| u.cached_apk.is_none())));

        // 官方源确认已是最新版本时才清空 pending。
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
