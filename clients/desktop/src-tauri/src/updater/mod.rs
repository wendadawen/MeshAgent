//! 桌面端应用内自动更新薄适配层：复用 `mesh-updater` 状态机、操作互斥锁、配置与资产白名单，
//! 此处仅保留 `tauri-plugin-updater` 下载安装与托管 Hub 停机重启。

use std::time::Duration;

use mesh_connector::BRIDGE_EVENT_NAME;
use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    ConfigError, SetUpdateConfigInput, UpdateStateDto, UpdaterConfigDto, UpdaterCore,
    apply_config_in_dir, apply_mirror_prefix, build_check_attempts, build_download_attempts,
    is_allowed_endpoint_download, load_config_in_dir, system_proxy_url,
};
use tauri::{AppHandle, Emitter, Manager, State, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::commands::DesktopState;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub struct PendingUpdate {
    update: Update,
    winning_prefix: Option<String>,
}

/// 桌面端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<PendingUpdate>;

fn publish(app: &AppHandle, state: &UpdaterState, next: UpdateStateDto) -> UpdateStateDto {
    state.publish(next, |event| {
        let _ = app.emit(BRIDGE_EVENT_NAME, event);
    })
}

fn fail(
    app: &AppHandle,
    state: &UpdaterState,
    current: String,
    code: ErrorCode,
    message: String,
) -> ErrorPayload {
    publish(
        app,
        state,
        UpdateStateDto::Error {
            current,
            message: message.clone(),
        },
    );
    ErrorPayload::new(code, message)
}

fn map_config_err(err: ConfigError) -> ErrorPayload {
    match err {
        ConfigError::InvalidMirror(msg) => ErrorPayload::new(ErrorCode::InvalidInput, msg),
        ConfigError::Storage(msg) => ErrorPayload::new(ErrorCode::Storage, msg),
    }
}

fn configured_endpoints(app: &AppHandle) -> Vec<Url> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|cfg| cfg.get("endpoints"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| Url::parse(s).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn is_configured(app: &AppHandle) -> bool {
    app.config().plugins.0.get("updater").is_some_and(|cfg| {
        cfg.get("pubkey")
            .and_then(|v| v.as_str())
            .is_some_and(|k| !k.is_empty())
            && !configured_endpoints(app).is_empty()
    })
}

async fn try_check_source(
    app: &AppHandle,
    base_endpoints: &[Url],
    prefix: Option<&str>,
    proxy: Option<&Url>,
) -> Result<Option<Update>, String> {
    let mut builder = app.updater_builder().timeout(DOWNLOAD_TIMEOUT);
    // 无论镜像还是直连回落，未显式传代理时一律关闭代理，确保故障系统代理能真正被绕过。
    builder = match proxy {
        Some(url) => builder.proxy(url.clone()),
        None => builder.no_proxy(),
    };
    let mapped = base_endpoints
        .iter()
        .map(|url| apply_mirror_prefix(prefix, url))
        .collect();
    let updater = builder
        .endpoints(mapped)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())?;
    let found = tokio::time::timeout(CHECK_TIMEOUT, updater.check())
        .await
        .map_err(|_| "检查更新超时".to_owned())?
        .map_err(|e| e.to_string())?;
    if let Some(ref update) = found
        && !is_allowed_endpoint_download(base_endpoints, &update.download_url)
    {
        tracing::warn!(prefix = ?prefix, url = %update.download_url, "更新源安装包地址不属于官方仓库，切换下一个源");
        return Err("更新清单中的安装包地址不属于官方发布仓库".into());
    }
    Ok(found)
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
    if !is_configured(&app) {
        return Ok(publish(
            &app,
            &state,
            UpdateStateDto::Error {
                current,
                message: "当前构建未配置更新公钥或地址".into(),
            },
        ));
    }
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
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints(&app);
    let mut checked: Option<(Option<Update>, Option<String>)> = None;
    let mut last_error: Option<String> = None;

    for (prefix, use_proxy) in build_check_attempts(&cfg, proxy.is_some()) {
        let active_proxy = use_proxy.then_some(proxy.as_ref()).flatten();
        match try_check_source(&app, &base_endpoints, prefix.as_deref(), active_proxy).await {
            Ok(found) => {
                checked = Some((found, prefix));
                break;
            }
            Err(err) => {
                tracing::debug!(prefix = ?prefix, error = %err, "检查更新尝试失败");
                last_error = Some(err);
            }
        }
    }

    let Some((maybe_update, winning_prefix)) = checked else {
        let raw = last_error.unwrap_or_else(|| "无法连接到更新服务".into());
        let message = if raw.contains("Could not fetch a valid release JSON") {
            "未获取到更新清单（仓库尚未发布正式版本，或网络不可达）".into()
        } else {
            raw
        };
        return Ok(publish(
            &app,
            &state,
            UpdateStateDto::Error { current, message },
        ));
    };
    let Some(update) = maybe_update else {
        state.set_pending(None);
        return Ok(publish(&app, &state, UpdateStateDto::UpToDate { current }));
    };

    let version = update.version.clone();
    let notes = update.body.clone().filter(|s| !s.trim().is_empty());
    state.set_pending(Some(PendingUpdate {
        update,
        winning_prefix,
    }));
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

#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
    desktop: State<'_, DesktopState>,
) -> Result<Option<String>, ErrorPayload> {
    let Some(_guard) = state.try_lock_operation() else {
        return Ok(None);
    };
    let current = app.package_info().version.to_string();
    let Some(PendingUpdate {
        mut update,
        winning_prefix,
    }) = state.take_pending()
    else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let base_endpoints = configured_endpoints(&app);
    if !is_allowed_endpoint_download(&base_endpoints, &update.download_url) {
        return Err(fail(
            &app,
            &state,
            current,
            ErrorCode::Forbidden,
            "更新清单中的安装包地址不属于官方发布仓库".into(),
        ));
    }

    let version = update.version.clone();
    let dir = app.path().app_data_dir().ok();
    let cfg = load_config_in_dir(dir.as_deref()).await;
    let proxy = system_proxy_url();
    let original_url = update.download_url.clone();
    let candidates = build_download_attempts(
        winning_prefix.as_deref(),
        &cfg,
        proxy.is_some(),
        &original_url,
    );
    let emit_progress = |percent| {
        publish(
            &app,
            &state,
            UpdateStateDto::Downloading {
                current: current.clone(),
                version: version.clone(),
                percent,
            },
        );
    };

    let mut downloaded_bytes: Option<Vec<u8>> = None;
    let mut last_error: Option<String> = None;
    for (url, _prefix, use_proxy) in candidates {
        update.download_url = url;
        update.proxy = use_proxy.then_some(proxy.as_ref()).flatten().cloned();
        update.no_proxy = update.proxy.is_none();
        emit_progress(0);
        let (mut downloaded, mut last_percent) = (0_u64, 0_u64);
        match update
            .download(
                |chunk, total| {
                    downloaded += chunk as u64;
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let percent = (100 * downloaded / total).min(100);
                        if percent != last_percent {
                            last_percent = percent;
                            emit_progress(percent);
                        }
                    }
                },
                || {},
            )
            .await
        {
            Ok(bytes) => {
                downloaded_bytes = Some(bytes);
                break;
            }
            Err(err) => {
                tracing::warn!(error = %err, "更新包下载尝试失败，切换下一个地址");
                last_error = Some(err.to_string());
            }
        }
    }

    let restore = |mut u: Update| {
        u.download_url = original_url.clone();
        state.set_pending(Some(PendingUpdate {
            update: u,
            winning_prefix: winning_prefix.clone(),
        }));
    };
    let Some(bytes) = downloaded_bytes else {
        restore(update);
        let msg = last_error.unwrap_or_else(|| "下载更新包失败".into());
        return Err(fail(&app, &state, current, ErrorCode::Transport, msg));
    };

    publish(
        &app,
        &state,
        UpdateStateDto::Installing {
            current: current.clone(),
            version,
        },
    );
    // Windows 安装器要替换运行中的 exe，必须先停机；其它平台仅在安装成功、准备重启时停止。
    #[cfg(windows)]
    let installed = install_on_windows(
        desktop.local_hub.stop_embedded_for_update().await,
        || update.install(&bytes).map_err(|err| err.to_string()),
        desktop.local_hub.start(),
    )
    .await;
    #[cfg(not(windows))]
    let installed = update
        .install(&bytes)
        .map_err(|err| format!("安装更新失败: {err}"));
    if let Err(message) = installed {
        restore(update);
        return Err(fail(&app, &state, current, ErrorCode::Storage, message));
    }
    #[cfg(not(windows))]
    if let Err(err) = desktop.local_hub.stop_embedded_for_update().await {
        tracing::warn!("更新已安装，重启前停止内嵌 Hub 失败: {err}");
    }
    app.restart();
}

#[cfg(any(windows, test))]
async fn install_on_windows(
    stopped: Result<bool, String>,
    install: impl FnOnce() -> Result<(), String>,
    restart: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let stopped = stopped.map_err(|err| format!("安装前停止内嵌 Hub 失败: {err}"))?;
    if let Err(err) = install() {
        let mut message = format!("安装更新失败: {err}");
        if stopped && let Err(err) = restart.await {
            message.push_str(&format!("；恢复内嵌 Hub 失败: {err}"));
        }
        return Err(message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::install_on_windows;

    #[tokio::test]
    async fn windows_install_restores_only_the_hub_stopped_by_this_attempt() {
        for stopped in [false, true] {
            for installed in [false, true] {
                let mut restarted = false;
                let result = install_on_windows(
                    Ok(stopped),
                    || {
                        if installed {
                            Ok(())
                        } else {
                            Err("磁盘不足".into())
                        }
                    },
                    async {
                        restarted = true;
                        Ok(())
                    },
                )
                .await;
                assert_eq!(restarted, stopped && !installed);
                assert_eq!(result.is_ok(), installed);
            }
        }
        let result = install_on_windows(Ok(true), || Err("磁盘不足".into()), async {
            Err("端口占用".into())
        })
        .await;
        assert!(matches!(result, Err(msg) if msg.contains("磁盘不足") && msg.contains("端口占用")));
        let mut attempted = false;
        let result = install_on_windows(
            Err("无法停止".into()),
            || {
                attempted = true;
                Ok(())
            },
            async { Ok(()) },
        )
        .await;
        assert!(result.is_err() && !attempted);
    }
}
