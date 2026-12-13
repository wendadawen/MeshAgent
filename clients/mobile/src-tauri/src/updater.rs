//! 移动端应用内更新薄适配层：状态机、操作互斥锁、配置读写与验签下载均复用 `mesh-updater`，
//! 下载完成后将本地安全 APK 路径交给 Kotlin 极简安装器核验证书并调起系统安装。

// Android IPC 线程的栈空间有限，禁止内嵌过大的异步状态机。
#![deny(clippy::large_futures)]

use std::path::PathBuf;

use mesh_connector::BRIDGE_EVENT_NAME;
use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    ConfigError, EMBEDDED_PUBKEY, SetUpdateConfigInput, UpdateStateDto, UpdaterConfigDto,
    UpdaterCore, VerifiedAndroidRelease, apply_config_in_dir, check_android_update,
    cleanup_stale_apks, download_verified_apk, github_repo, load_config_in_dir,
};
use tauri::{AppHandle, Emitter, Manager, State};

/// 移动端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<VerifiedAndroidRelease>;

fn publish(app: &AppHandle, state: &UpdaterState, next: UpdateStateDto) -> UpdateStateDto {
    state.publish(next, |event| {
        let _ = app.emit(BRIDGE_EVENT_NAME, event);
    })
}

fn apk_cache_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join("updates"))
}

fn map_config_err(err: ConfigError) -> ErrorPayload {
    match err {
        ConfigError::InvalidMirror(msg) => ErrorPayload::new(ErrorCode::InvalidInput, msg),
        ConfigError::Storage(msg) => ErrorPayload::new(ErrorCode::Storage, msg),
    }
}

/// 启动时异步清理过期的 `.part` 与旧版 APK 缓存。
pub fn spawn_startup_cleanup(app: AppHandle) {
    let current = app.package_info().version.to_string();
    let Some(dir) = apk_cache_dir(&app) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        cleanup_stale_apks(&dir, &current).await;
    });
}

#[tauri::command]
pub fn mesh_update_state(app: AppHandle, state: State<'_, UpdaterState>) -> UpdateStateDto {
    state.snapshot(&app.package_info().version.to_string())
}

#[tauri::command]
pub async fn mesh_update_config(app: AppHandle) -> UpdaterConfigDto {
    let dir = app.path().app_data_dir().ok();
    UpdaterConfigDto::from_config(&load_config_in_dir(dir.as_deref()).await)
}

#[tauri::command]
pub async fn mesh_set_update_config(
    app: AppHandle,
    input: SetUpdateConfigInput,
) -> Result<UpdaterConfigDto, ErrorPayload> {
    let dir = app.path().app_data_dir().ok();
    apply_config_in_dir(dir.as_deref(), input)
        .await
        .map_err(map_config_err)
}

#[tauri::command]
pub async fn mesh_update_check(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<UpdateStateDto, ErrorPayload> {
    let current = app.package_info().version.to_string();
    let Some(_guard) = state.try_lock_operation() else {
        return Ok(state.snapshot(&current));
    };
    publish(
        &app,
        &state,
        UpdateStateDto::Checking {
            current: current.clone(),
        },
    );

    let dir = app.path().app_data_dir().ok();
    let cfg = load_config_in_dir(dir.as_deref()).await;
    match check_android_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await {
        Ok(Some(release)) => {
            let (version, notes) = (release.version.clone(), release.notes.clone());
            state.set_pending(Some(release));
            Ok(publish(
                &app,
                &state,
                UpdateStateDto::Available {
                    current,
                    version,
                    notes,
                },
            ))
        }
        Ok(None) => {
            state.set_pending(None);
            Ok(publish(&app, &state, UpdateStateDto::UpToDate { current }))
        }
        Err(message) => Ok(publish(
            &app,
            &state,
            UpdateStateDto::Error { current, message },
        )),
    }
}

/// 下载并校验已发现的 Android APK；成功时返回本地安全路径供 Android 原生安装器核验证书后拉起安装。
#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<Option<String>, ErrorPayload> {
    let Some(_guard) = state.try_lock_operation() else {
        return Ok(None);
    };
    let current = app.package_info().version.to_string();
    let Some(release) = state.take_pending() else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let Some(dest_dir) = apk_cache_dir(&app) else {
        state.set_pending(Some(release));
        return Err(ErrorPayload::new(
            ErrorCode::Storage,
            "无法定位更新缓存目录",
        ));
    };

    let version = release.version.clone();
    let dir = app.path().app_data_dir().ok();
    let cfg = load_config_in_dir(dir.as_deref()).await;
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
            publish(
                &app,
                &state,
                UpdateStateDto::Error {
                    current,
                    message: message.clone(),
                },
            );
            return Err(ErrorPayload::new(ErrorCode::Transport, message));
        }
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
        },
    );
    Ok(Some(path.to_string_lossy().into_owned()))
}
