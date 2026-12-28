//! 移动端应用内更新薄适配层：状态机、操作互斥锁、配置读写与验签下载均复用 `mesh-updater`，
//! 下载完成后将本地安全 APK 路径交给 Kotlin 极简安装器核验证书并调起系统安装。

// Android IPC 线程的栈空间有限，禁止内嵌过大的异步状态机。
#![deny(clippy::large_futures)]

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, UpdateStateDto, UpdaterCore, VerifiedAndroidRelease,
    check_android_update, cleanup_stale_apks, download_verified_apk, github_repo,
};
use tauri::{AppHandle, State};

use crate::tauri_shared::{
    MANUAL_UPDATE_LOCK_TIMEOUT, app_version, load_update_config, publish_update_error,
    publish_update_state, update_cache_dir, updater_busy_error,
};

/// 移动端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<VerifiedAndroidRelease>;

fn publish(app: &AppHandle, state: &UpdaterState, next: UpdateStateDto) -> UpdateStateDto {
    publish_update_state(app, state, next)
}

crate::tauri_shared::define_shared_updater_commands!(UpdaterState);

/// 启动时异步清理过期的 `.part` 与旧版 APK 缓存。
pub fn spawn_startup_cleanup(app: AppHandle) {
    let current = app_version(&app);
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
    let current = app_version(&app);
    let Some(_guard) = state
        .lock_operation_timeout(MANUAL_UPDATE_LOCK_TIMEOUT)
        .await
    else {
        return Err(updater_busy_error());
    };
    let existing_available =
        state.with_pending(|p| p.map(|item| (item.version.clone(), item.notes.clone())));
    publish(
        &app,
        &state,
        UpdateStateDto::Checking {
            current: current.clone(),
        },
    );

    let cfg = load_update_config(&app).await;
    match check_android_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await {
        Ok(ProbeOutcome::Found { release, .. }) => {
            let (version, notes) = (release.version.clone(), release.notes.clone());
            state.set_pending(Some(release));
            Ok(publish(
                &app,
                &state,
                UpdateStateDto::Available {
                    current,
                    version,
                    notes,
                    protocol_version: None,
                },
            ))
        }
        Ok(ProbeOutcome::UpToDate { official_error }) => {
            // 若仅镜像返回无更新且官方源探测失败，保留已验签的待安装版本避免陈旧镜像误清空更新提示。
            if official_error.is_some()
                && let Some((version, notes)) = existing_available
            {
                return Ok(publish(
                    &app,
                    &state,
                    UpdateStateDto::Available {
                        current,
                        version,
                        notes,
                        protocol_version: None,
                    },
                ));
            }
            state.set_pending(None);
            Ok(publish(&app, &state, UpdateStateDto::UpToDate { current }))
        }
        Err(message) => {
            // 检查报错切入 Error 态前同步清空 pending，保持状态机与待安装版本严格一致。
            state.set_pending(None);
            Ok(publish(
                &app,
                &state,
                UpdateStateDto::Error { current, message },
            ))
        }
    }
}

/// 下载并校验已发现的 Android APK；成功时返回本地安全路径供 Android 原生安装器核验证书后拉起安装。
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
    let current = app_version(&app);
    let Some(release) = state.take_pending() else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let Some(dest_dir) = update_cache_dir(&app) else {
        state.set_pending(Some(release));
        return Err(publish_update_error(
            &app,
            &state,
            current,
            ErrorCode::Storage,
            "无法定位更新缓存目录".into(),
        ));
    };

    let version = release.version.clone();
    let cfg = load_update_config(&app).await;
    let downloaded = download_verified_apk(&release, &current, &cfg, &dest_dir, |percent| {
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
            state.set_pending(Some(release));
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
        state.set_pending(Some(release));
        return Err(publish_update_error(
            &app,
            &state,
            current,
            ErrorCode::Storage,
            "下载的安装包路径无效".into(),
        ));
    };

    // 保留 pending 句柄并回到 Available 状态：若用户在 Android 系统安装器里取消或去开未知来源权限，返回后可直接重试。
    let notes = release.notes.clone();
    state.set_pending(Some(release));
    publish(
        &app,
        &state,
        UpdateStateDto::Available {
            current,
            version,
            notes,
            protocol_version: None,
        },
    );
    Ok(Some(path_str))
}
