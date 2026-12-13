//! 移动端应用内更新（Android 经由 `mesh-updater` 完成 minisign 验签与 SHA-256 校验下载，
//! 下载完成后将本地安全 APK 路径交给 Kotlin 极简安装器做包名/签名证书二次核验并调起系统安装）。

// Android IPC 线程的栈空间有限，禁止内嵌过大的异步状态机。
#![deny(clippy::large_futures)]

use std::path::PathBuf;
use std::sync::Mutex;

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    EMBEDDED_PUBKEY, SetUpdateConfigInput, UpdateStateDto, UpdaterConfig, UpdaterConfigDto,
    VerifiedAndroidRelease, check_android_update, cleanup_stale_apks, download_verified_apk,
    github_repo, load_config, normalize_mirror_prefix, save_config,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::BRIDGE_EVENT_NAME;

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum UpdateBridgeEvent<'a> {
    UpdateChanged { update: &'a UpdateStateDto },
}

/// 移动端更新状态容器（全局单例挂载到 Tauri State）。
#[derive(Default)]
pub struct UpdaterState {
    current: Mutex<Option<UpdateStateDto>>,
    pending: Mutex<Option<VerifiedAndroidRelease>>,
    operation: tokio::sync::Mutex<()>,
}

impl UpdaterState {
    pub fn snapshot(&self, app: &AppHandle) -> UpdateStateDto {
        let version = app.package_info().version.to_string();
        match self.current.lock() {
            Ok(guard) => guard
                .clone()
                .unwrap_or(UpdateStateDto::Idle { current: version }),
            Err(_) => UpdateStateDto::Idle { current: version },
        }
    }

    fn publish(&self, app: &AppHandle, next: UpdateStateDto) -> UpdateStateDto {
        if let Ok(mut guard) = self.current.lock() {
            *guard = Some(next.clone());
        }
        let _ = app.emit(
            BRIDGE_EVENT_NAME,
            UpdateBridgeEvent::UpdateChanged { update: &next },
        );
        next
    }
}

fn config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("updater.json"))
}

fn apk_cache_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join("updates"))
}

async fn load_app_config(app: &AppHandle) -> UpdaterConfig {
    match config_path(app) {
        Some(path) => load_config(&path).await,
        None => UpdaterConfig::default(),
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
    state.snapshot(&app)
}

#[tauri::command]
pub async fn mesh_update_config(app: AppHandle) -> UpdaterConfigDto {
    let cfg = load_app_config(&app).await;
    UpdaterConfigDto::from_config(&cfg)
}

#[tauri::command]
pub async fn mesh_set_update_config(
    app: AppHandle,
    input: SetUpdateConfigInput,
) -> Result<UpdaterConfigDto, ErrorPayload> {
    let custom_url = if input.custom_url.trim().is_empty() {
        String::new()
    } else {
        normalize_mirror_prefix(&input.custom_url).ok_or_else(|| {
            ErrorPayload::new(
                ErrorCode::InvalidInput,
                "自定义镜像地址必须是以 https:// 开头的有效网址",
            )
        })?
    };
    let cfg = UpdaterConfig {
        mode: input.mode,
        custom_url,
        auto_check: input.auto_check,
    };
    let path = config_path(&app)
        .ok_or_else(|| ErrorPayload::new(ErrorCode::Storage, "无法定位应用配置目录"))?;
    save_config(&path, &cfg)
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::Storage, err))?;
    Ok(UpdaterConfigDto::from_config(&cfg))
}

#[tauri::command]
pub async fn mesh_update_check(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<UpdateStateDto, ErrorPayload> {
    let current = app.package_info().version.to_string();
    let Ok(_guard) = state.operation.try_lock() else {
        return Ok(state.snapshot(&app));
    };
    state.publish(
        &app,
        UpdateStateDto::Checking {
            current: current.clone(),
        },
    );

    let cfg = load_app_config(&app).await;
    match check_android_update(github_repo(), EMBEDDED_PUBKEY, &current, &cfg).await {
        Ok(Some(release)) => {
            let version = release.version.clone();
            let notes = release.notes.clone();
            if let Ok(mut pending) = state.pending.lock() {
                *pending = Some(release);
            }
            Ok(state.publish(
                &app,
                UpdateStateDto::Available {
                    current,
                    version,
                    notes,
                },
            ))
        }
        Ok(None) => {
            if let Ok(mut pending) = state.pending.lock() {
                *pending = None;
            }
            Ok(state.publish(&app, UpdateStateDto::UpToDate { current }))
        }
        Err(message) => Ok(state.publish(&app, UpdateStateDto::Error { current, message })),
    }
}

/// 下载并校验已发现的 Android APK；成功时返回本地安全路径供 Android 原生安装器核验证书后拉起安装。
#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<Option<String>, ErrorPayload> {
    let Ok(_guard) = state.operation.try_lock() else {
        return Ok(None);
    };
    let current = app.package_info().version.to_string();
    let pending = state.pending.lock().ok().and_then(|mut guard| guard.take());
    let Some(release) = pending else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let Some(dest_dir) = apk_cache_dir(&app) else {
        if let Ok(mut slot) = state.pending.lock() {
            *slot = Some(release);
        }
        return Err(ErrorPayload::new(
            ErrorCode::Storage,
            "无法定位更新缓存目录",
        ));
    };

    let version = release.version.clone();
    let cfg = load_app_config(&app).await;
    let app_for_progress = app.clone();
    let current_for_progress = current.clone();
    let version_for_progress = version.clone();

    let downloaded = download_verified_apk(&release, &current, &cfg, &dest_dir, |percent| {
        state.publish(
            &app_for_progress,
            UpdateStateDto::Downloading {
                current: current_for_progress.clone(),
                version: version_for_progress.clone(),
                percent,
            },
        );
    })
    .await;

    let path = match downloaded {
        Ok(path) => path,
        Err(message) => {
            if let Ok(mut slot) = state.pending.lock() {
                *slot = Some(release);
            }
            state.publish(
                &app,
                UpdateStateDto::Error {
                    current,
                    message: message.clone(),
                },
            );
            return Err(ErrorPayload::new(ErrorCode::Transport, message));
        }
    };

    // 保留 pending 句柄并回到 Available 状态：系统安装器由 Android 原生接管，若用户取消安装或去开未知来源权限，返回应用后可随时重试，不会永久卡在 Installing。
    let notes = release.notes.clone();
    if let Ok(mut slot) = state.pending.lock() {
        *slot = Some(release);
    }
    state.publish(
        &app,
        UpdateStateDto::Available {
            current,
            version,
            notes,
        },
    );
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::UpdaterState;

    #[test]
    fn updater_operation_lock_rejects_reentrant_install() {
        let state = UpdaterState::default();
        let guard = state.operation.try_lock();
        assert!(guard.is_ok());
        assert!(state.operation.try_lock().is_err());
        drop(guard);
        assert!(state.operation.try_lock().is_ok());
    }
}
