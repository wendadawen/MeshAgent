//! 桌面端应用内自动更新：复用 `mesh-updater` 统一镜像路由与配置，支持进度上报、验签安装与停机重启。
//!
//! 采用「发现后提示，用户确认再下载安装」模式，不在后台静默重启打断对话。

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    SetUpdateConfigInput, UpdateStateDto, UpdaterConfig, UpdaterConfigDto, apply_mirror_prefix,
    build_check_attempts, build_download_attempts, github_repo, is_allowed_release_asset,
    load_config, normalize_mirror_prefix, save_config, system_proxy_url,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::BRIDGE_EVENT_NAME;
use crate::commands::DesktopState;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum UpdateBridgeEvent<'a> {
    UpdateChanged { update: &'a UpdateStateDto },
}

struct PendingUpdate {
    update: Update,
    winning_prefix: Option<String>,
}

/// 桌面端更新状态容器（全局单例挂载到 Tauri State）。
#[derive(Default)]
pub struct UpdaterState {
    current: Mutex<Option<UpdateStateDto>>,
    pending: Mutex<Option<PendingUpdate>>,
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

async fn load_app_config(app: &AppHandle) -> UpdaterConfig {
    match config_path(app) {
        Some(path) => load_config(&path).await,
        None => UpdaterConfig::default(),
    }
}

fn friendly_check_error(raw: &str) -> String {
    if raw.contains("Could not fetch a valid release JSON") {
        return "未获取到更新清单（仓库尚未发布正式版本，或网络不可达）".into();
    }
    raw.to_string()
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

fn github_repo_from_endpoint(endpoint: &Url) -> Option<String> {
    if endpoint.scheme() != "https"
        || !endpoint
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
    {
        return None;
    }
    let mut segs = endpoint.path_segments()?;
    let owner = segs.next().filter(|s| !s.is_empty())?;
    let repo = segs.next().filter(|s| !s.is_empty())?;
    if segs.next() != Some("releases") {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn is_allowed_desktop_download(endpoints: &[Url], download_url: &Url) -> bool {
    let mut repos: Vec<String> = endpoints
        .iter()
        .filter_map(github_repo_from_endpoint)
        .collect();
    if repos.is_empty() {
        repos.push(github_repo().to_owned());
    }
    repos.iter().any(|repo| {
        if is_allowed_release_asset(repo, download_url) {
            return true;
        }
        let latest_prefix = format!("https://github.com/{repo}/releases/latest/download/");
        download_url.scheme() == "https"
            && download_url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
            && download_url.as_str().starts_with(&latest_prefix)
    })
}

fn is_configured(app: &AppHandle) -> bool {
    app.config().plugins.0.get("updater").is_some_and(|cfg| {
        cfg.get("pubkey")
            .and_then(|v| v.as_str())
            .is_some_and(|k| !k.is_empty())
            && !configured_endpoints(app).is_empty()
    })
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
    if !is_configured(&app) {
        return Ok(state.publish(
            &app,
            UpdateStateDto::Error {
                current,
                message: "当前构建未配置更新公钥或地址".into(),
            },
        ));
    }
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
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints(&app);
    let attempts = build_check_attempts(&cfg, proxy.is_some());

    let mut checked: Option<(Option<Update>, Option<String>)> = None;
    let mut last_error: Option<String> = None;

    for (prefix, use_proxy) in &attempts {
        let mut builder = app.updater_builder().timeout(DOWNLOAD_TIMEOUT);
        if *use_proxy && let Some(proxy_url) = proxy.as_ref() {
            builder = builder.proxy(proxy_url.clone());
        } else {
            // 无论镜像还是直连回落，均显式关闭代理，确保故障系统代理能真正被绕过。
            builder = builder.no_proxy();
        }
        let mapped: Vec<Url> = base_endpoints
            .iter()
            .map(|url| apply_mirror_prefix(prefix.as_deref(), url))
            .collect();
        builder = match builder.endpoints(mapped) {
            Ok(next) => next,
            Err(err) => {
                last_error = Some(err.to_string());
                continue;
            }
        };
        let updater = match builder.build() {
            Ok(u) => u,
            Err(err) => {
                last_error = Some(err.to_string());
                continue;
            }
        };
        match tokio::time::timeout(CHECK_TIMEOUT, updater.check()).await {
            Ok(Ok(Some(update)))
                if !is_allowed_desktop_download(&base_endpoints, &update.download_url) =>
            {
                tracing::warn!(
                    prefix = ?prefix,
                    url = %update.download_url,
                    "更新源返回的安装包地址不属于官方发布仓库，切换下一个源"
                );
                last_error = Some("更新清单中的安装包地址不属于官方发布仓库".into());
            }
            Ok(Ok(found)) => {
                checked = Some((found, prefix.clone()));
                break;
            }
            Ok(Err(err)) => {
                tracing::debug!(prefix = ?prefix, error = %err, "检查更新尝试失败");
                last_error = Some(err.to_string());
            }
            Err(_) => {
                last_error = Some("检查更新超时".into());
            }
        }
    }

    let Some((maybe_update, winning_prefix)) = checked else {
        let raw = last_error.unwrap_or_else(|| "无法连接到更新服务".into());
        let message = friendly_check_error(&raw);
        return Ok(state.publish(&app, UpdateStateDto::Error { current, message }));
    };

    let Some(update) = maybe_update else {
        if let Ok(mut pending) = state.pending.lock() {
            *pending = None;
        }
        return Ok(state.publish(&app, UpdateStateDto::UpToDate { current }));
    };

    let version = update.version.clone();
    let notes = update.body.clone().filter(|s| !s.trim().is_empty());
    if let Ok(mut pending) = state.pending.lock() {
        *pending = Some(PendingUpdate {
            update,
            winning_prefix,
        });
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

#[tauri::command]
pub async fn mesh_update_install(
    app: AppHandle,
    state: State<'_, UpdaterState>,
    desktop: State<'_, DesktopState>,
) -> Result<Option<String>, ErrorPayload> {
    let Ok(_guard) = state.operation.try_lock() else {
        return Ok(None);
    };
    let current = app.package_info().version.to_string();
    let pending = state.pending.lock().ok().and_then(|mut guard| guard.take());
    let Some(PendingUpdate {
        mut update,
        winning_prefix,
    }) = pending
    else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };

    let base_endpoints = configured_endpoints(&app);
    if !is_allowed_desktop_download(&base_endpoints, &update.download_url) {
        let message = "更新清单中的安装包地址不属于官方发布仓库".to_owned();
        state.publish(
            &app,
            UpdateStateDto::Error {
                current,
                message: message.clone(),
            },
        );
        return Err(ErrorPayload::new(ErrorCode::Forbidden, message));
    }

    let version = update.version.clone();
    let cfg = load_app_config(&app).await;
    let proxy = system_proxy_url();
    let original_url = update.download_url.clone();
    let candidates = build_download_attempts(
        winning_prefix.as_deref(),
        &cfg,
        proxy.is_some(),
        &original_url,
    );

    let mut downloaded_bytes: Option<Vec<u8>> = None;
    let mut last_error: Option<String> = None;

    for (url, _prefix, use_proxy) in candidates {
        update.download_url = url;
        if use_proxy && let Some(proxy_url) = proxy.as_ref() {
            update.proxy = Some(proxy_url.clone());
            update.no_proxy = false;
        } else {
            update.proxy = None;
            update.no_proxy = true;
        }
        state.publish(
            &app,
            UpdateStateDto::Downloading {
                current: current.clone(),
                version: version.clone(),
                percent: 0,
            },
        );
        let mut downloaded = 0_u64;
        let mut last_percent = 0_u64;
        let res = update
            .download(
                |chunk, total| {
                    downloaded += chunk as u64;
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let percent = (100 * downloaded / total).min(100);
                        if percent != last_percent {
                            last_percent = percent;
                            state.publish(
                                &app,
                                UpdateStateDto::Downloading {
                                    current: current.clone(),
                                    version: version.clone(),
                                    percent,
                                },
                            );
                        }
                    }
                },
                || {},
            )
            .await;
        match res {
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

    let Some(bytes) = downloaded_bytes else {
        restore_pending(&state, update, original_url, winning_prefix);
        let message = last_error.unwrap_or_else(|| "下载更新包失败".into());
        state.publish(
            &app,
            UpdateStateDto::Error {
                current,
                message: message.clone(),
            },
        );
        return Err(ErrorPayload::new(ErrorCode::Transport, message));
    };

    state.publish(
        &app,
        UpdateStateDto::Installing {
            current: current.clone(),
            version: version.clone(),
        },
    );
    #[cfg(windows)]
    // Windows 下 `update.install` 启动安装器后会立即退出当前进程且运行中的 exe 会被文件锁占用，需提前停掉托管 Hub。
    desktop.local_hub.stop_managed();
    if let Err(err) = update.install(&bytes) {
        // 安装失败同样恢复待安装句柄，允许用户解决权限或磁盘问题后直接重试。
        restore_pending(&state, update, original_url, winning_prefix);
        let message = format!("安装更新失败: {err}");
        state.publish(
            &app,
            UpdateStateDto::Error {
                current,
                message: message.clone(),
            },
        );
        return Err(ErrorPayload::new(ErrorCode::Storage, message));
    }
    #[cfg(not(windows))]
    // 重启前先回收由本桌面端托管的同机 Hub 进程，避免升级后遗留旧版常驻进程。
    desktop.local_hub.stop_managed();
    app.restart();
}

fn restore_pending(
    state: &UpdaterState,
    mut update: Update,
    original_url: Url,
    winning_prefix: Option<String>,
) {
    update.download_url = original_url;
    if let Ok(mut slot) = state.pending.lock() {
        *slot = Some(PendingUpdate {
            update,
            winning_prefix,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_download_url_must_match_configured_release_repo() -> Result<(), url::ParseError> {
        let endpoints = vec![Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/latest/download/latest.json",
        )?];
        let tagged = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
        )?;
        let latest = Url::parse(
            "https://github.com/wendadawen/MeshAgent/releases/latest/download/MeshAgent.app.tar.gz",
        )?;
        assert!(is_allowed_desktop_download(&endpoints, &tagged));
        assert!(is_allowed_desktop_download(&endpoints, &latest));

        for rejected in [
            "http://github.com/wendadawen/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
            "http://127.0.0.1:8080/MeshAgent.app.tar.gz",
            "https://evil.example/MeshAgent.app.tar.gz",
            "https://github.com/evil/MeshAgent/releases/download/v0.5.32/MeshAgent.app.tar.gz",
            "https://github.com/wendadawen/MeshAgent/releases/download/../../evil/MeshAgent/a.tar.gz",
            "https://user:pass@github.com/wendadawen/MeshAgent/releases/download/v0.5.32/a.tar.gz",
        ] {
            let url = Url::parse(rejected)?;
            assert!(
                !is_allowed_desktop_download(&endpoints, &url),
                "应拒绝非法更新下载地址: {rejected}"
            );
        }
        Ok(())
    }

    #[test]
    fn updater_operation_lock_rejects_reentrant_calls() {
        let state = UpdaterState::default();
        let guard = state.operation.try_lock();
        assert!(guard.is_ok());
        assert!(state.operation.try_lock().is_err());
        drop(guard);
        assert!(state.operation.try_lock().is_ok());
    }
}
