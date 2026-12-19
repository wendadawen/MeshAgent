//! 桌面端应用内自动更新薄适配层：复用 `mesh-updater` 状态机、操作互斥锁、配置与资产白名单，
//! 此处仅保留 `tauri-plugin-updater` 下载安装、磁盘缓存与托管 Hub 停机重启。

mod cache;
mod install;
mod schedule;

use std::path::PathBuf;
use std::time::Duration;

use mesh_connector::BRIDGE_EVENT_NAME;
use mesh_protocol::{ErrorCode, ErrorPayload};
#[cfg(windows)]
use mesh_updater::clear_install_record_in_dir;
use mesh_updater::{
    SetUpdateConfigInput, UpdateStateDto, UpdaterConfig, UpdaterConfigDto, UpdaterCore,
    apply_config_in_dir, apply_mirror_prefix, build_check_attempts, build_download_attempts,
    is_allowed_endpoint_download, load_config_in_dir, now_unix_ms, read_config_dto,
    record_install_attempt_in_dir, system_proxy_url,
};
pub use schedule::{notify_window_resumed, start_background_scheduler};
use tauri::{AppHandle, Emitter, Manager, State, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::commands::DesktopState;
use cache::{
    check_install_location_writable, remove_cache_file, update_cache_dir, write_update_cache,
};
use install::install_blocking;
#[cfg(windows)]
use install::install_on_windows;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub struct PendingUpdate {
    update: Update,
    winning_prefix: Option<String>,
    /// 已预下载落盘的更新包路径（避免整包常驻堆内存与安装时 `clone()`）。
    ready_file: Option<PathBuf>,
}

impl PendingUpdate {
    pub(crate) fn is_ready_for(&self, version: &str) -> bool {
        self.update.version == version && self.ready_file.as_ref().is_some_and(|p| p.is_file())
    }

    fn ready_summary(&self) -> Option<(String, Option<String>)> {
        if self.ready_file.as_ref().is_some_and(|p| p.is_file()) {
            let notes = self.update.body.clone().filter(|s| !s.trim().is_empty());
            Some((self.update.version.clone(), notes))
        } else {
            None
        }
    }
}

/// 桌面端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<PendingUpdate>;

pub(crate) fn publish(
    app: &AppHandle,
    state: &UpdaterState,
    next: UpdateStateDto,
) -> UpdateStateDto {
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
    let message = state.publish_error(current, message, |event| {
        let _ = app.emit(BRIDGE_EVENT_NAME, event);
    });
    ErrorPayload::new(code, message)
}

pub(crate) fn configured_endpoints(app: &AppHandle) -> Vec<Url> {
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

pub(crate) fn is_configured(app: &AppHandle) -> bool {
    app.config().plugins.0.get("updater").is_some_and(|cfg| {
        cfg.get("pubkey")
            .and_then(|v| v.as_str())
            .is_some_and(|k| !k.is_empty())
            && !configured_endpoints(app).is_empty()
    })
}

pub(crate) async fn check_sources(
    app: &AppHandle,
    base_endpoints: &[Url],
    cfg: &UpdaterConfig,
    proxy: Option<&Url>,
) -> Result<(Option<Update>, Option<String>), String> {
    let mut last_error: Option<String> = None;
    for (prefix, use_proxy) in build_check_attempts(cfg, proxy.is_some()) {
        let active_proxy = use_proxy.then_some(proxy).flatten();
        match try_check_source(app, base_endpoints, prefix.as_deref(), active_proxy).await {
            Ok(found) => return Ok((found, prefix)),
            Err(err) => {
                tracing::debug!(prefix = ?prefix, error = %err, "检查更新尝试失败");
                last_error = Some(err);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "无法连接到更新服务".into()))
}

pub(crate) async fn download_update_bytes(
    update: &mut Update,
    winning_prefix: Option<&str>,
    cfg: &UpdaterConfig,
    proxy: Option<&Url>,
    mut emit_progress: impl FnMut(u64),
) -> Result<Vec<u8>, String> {
    let original_url = update.download_url.clone();
    let candidates = build_download_attempts(winning_prefix, cfg, proxy.is_some(), &original_url);
    let mut last_error: Option<String> = None;
    for (url, _prefix, use_proxy) in candidates {
        update.download_url = url;
        update.proxy = use_proxy.then_some(proxy).flatten().cloned();
        update.no_proxy = update.proxy.is_none();
        emit_progress(0);
        let (mut downloaded, mut last_percent) = (0_u64, 0_u64);
        match update
            .download(
                |chunk, total| {
                    downloaded = downloaded.saturating_add(chunk as u64);
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let percent = downloaded
                            .saturating_mul(100)
                            .checked_div(total)
                            .unwrap_or(100)
                            .min(100);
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
            Ok(bytes) => return Ok(bytes),
            Err(err) => {
                tracing::warn!(error = %err, "更新包下载尝试失败，切换下一个地址");
                last_error = Some(err.to_string());
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "下载更新包失败".into()))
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
    read_config_dto(dir.as_deref()).await
}

#[tauri::command]
pub async fn mesh_set_update_config(
    app: AppHandle,
    input: SetUpdateConfigInput,
) -> Result<UpdaterConfigDto, ErrorPayload> {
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
    // 抢占正在后台静默检查/预下载的任务，绝不因后台持锁静默吞掉用户手动点击。
    schedule::preempt_silent_task(&app).await;
    let Some(_guard) = state.try_lock_operation() else {
        return Ok(state.snapshot(&current));
    };
    let existing_ready = state.with_pending(|p| p.and_then(PendingUpdate::ready_summary));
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
    let checked = check_sources(&app, &base_endpoints, &cfg, proxy.as_ref()).await;
    let (maybe_update, winning_prefix) = match checked {
        Ok(res) => {
            schedule::mark_checked(&app);
            res
        }
        Err(raw) => {
            // 离线或网络临时失败时，若磁盘已有就绪安装包，恢复 Ready 态而不破坏可安装状态。
            if let Some((version, notes)) = existing_ready {
                return Ok(publish(
                    &app,
                    &state,
                    UpdateStateDto::Ready {
                        current,
                        version,
                        notes,
                    },
                ));
            }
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
        }
    };
    let Some(update) = maybe_update else {
        if let Some(old) = state.take_pending() {
            remove_cache_file(old.ready_file);
        }
        return Ok(publish(&app, &state, UpdateStateDto::UpToDate { current }));
    };

    let version = update.version.clone();
    let notes = update.body.clone().filter(|s| !s.trim().is_empty());
    // 同版本已在后台静默预下载落盘就绪时，保留缓存文件并直接回到 Ready 态。
    if state.with_pending(|p| p.is_some_and(|item| item.is_ready_for(&version))) {
        return Ok(publish(
            &app,
            &state,
            UpdateStateDto::Ready {
                current,
                version,
                notes,
            },
        ));
    }
    if let Some(old) = state.take_pending() {
        remove_cache_file(old.ready_file);
    }
    state.set_pending(Some(PendingUpdate {
        update,
        winning_prefix,
        ready_file: None,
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
    schedule::preempt_silent_task(&app).await;
    let Some(_guard) = state.try_lock_operation() else {
        return Ok(None);
    };
    let current = app.package_info().version.to_string();
    let Some(PendingUpdate {
        mut update,
        winning_prefix,
        mut ready_file,
    }) = state.take_pending()
    else {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "没有待安装的新版本，请先检查更新",
        ));
    };
    let original_url = update.download_url.clone();
    let restore = |mut u: Update, cached: Option<PathBuf>| {
        u.download_url = original_url.clone();
        state.set_pending(Some(PendingUpdate {
            update: u,
            winning_prefix: winning_prefix.clone(),
            ready_file: cached,
        }));
    };
    if let Err(msg) = check_install_location_writable() {
        restore(update, ready_file);
        return Err(fail(&app, &state, current, ErrorCode::Storage, msg));
    }
    let base_endpoints = configured_endpoints(&app);
    if !is_allowed_endpoint_download(&base_endpoints, &update.download_url) {
        remove_cache_file(ready_file);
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
    let bytes = match load_or_download_bytes(
        DownloadContext {
            app: &app,
            state: &state,
            current: &current,
            version: &version,
            winning_prefix: winning_prefix.as_deref(),
            cfg: &cfg,
            proxy: proxy.as_ref(),
        },
        &mut update,
        &mut ready_file,
    )
    .await
    {
        Ok(b) => b,
        Err(msg) => {
            restore(update, None);
            return Err(fail(&app, &state, current, ErrorCode::Transport, msg));
        }
    };

    publish(
        &app,
        &state,
        UpdateStateDto::Installing {
            current: current.clone(),
            version: version.clone(),
        },
    );
    // 停机、安装与重启期间持闸门阻止 mesh_start_local_hub 复活旧版 Hub；失败时自动释放回滚。
    #[cfg(windows)]
    let mut gate = Some(desktop.local_hub.enter_update_gate());
    #[cfg(not(windows))]
    let gate = Some(desktop.local_hub.enter_update_gate());
    // 非 Windows 在替换磁盘安装包前先预解析内嵌 Hub 二进制与复用态 PID，避免覆盖后路径失效。
    #[cfg(not(windows))]
    let stop_plan = desktop.local_hub.prepare_embedded_stop().await;

    #[cfg(windows)]
    let (restored_update, installed) = {
        let stopped = desktop.local_hub.stop_embedded_for_update().await;
        let record_dir = dir.clone();
        let current_ver = current.clone();
        let target_ver = version.clone();
        install_on_windows(
            stopped,
            update,
            |u| async move {
                if let Err(err) = record_install_attempt_in_dir(
                    record_dir.as_deref(),
                    &current_ver,
                    &target_ver,
                    now_unix_ms(),
                )
                .await
                {
                    tracing::warn!(error = %err, "写入更新安装记录失败，继续执行安装");
                }
                let (returned, res) = install_blocking(u, bytes).await;
                if res.is_err() {
                    clear_install_record_in_dir(record_dir.as_deref()).await;
                }
                (returned, res)
            },
            || {
                gate.take();
            },
            || desktop.local_hub.start(),
        )
        .await
    };
    #[cfg(not(windows))]
    let (restored_update, installed) = {
        let (returned, res) = install_blocking(update, bytes).await;
        (returned, res.map_err(|err| format!("安装更新失败: {err}")))
    };
    if let Err(message) = installed {
        drop(gate);
        let keep_cache = !message.to_ascii_lowercase().contains("signature");
        if !keep_cache {
            remove_cache_file(ready_file.take());
        }
        if let Some(u) = restored_update {
            restore(u, ready_file);
        }
        return Err(fail(&app, &state, current, ErrorCode::Storage, message));
    }
    remove_cache_file(ready_file);
    #[cfg(not(windows))]
    {
        if let Err(err) =
            record_install_attempt_in_dir(dir.as_deref(), &current, &version, now_unix_ms()).await
        {
            tracing::warn!(error = %err, "写入更新安装记录失败，继续重启");
        }
        if let Err(err) = desktop.local_hub.stop_embedded_with_plan(stop_plan).await {
            tracing::warn!("更新已安装，重启前停止内嵌 Hub 失败: {err}");
        }
    }
    if let Some(g) = gate {
        g.commit();
    }
    app.restart();
}

struct DownloadContext<'a> {
    app: &'a AppHandle,
    state: &'a UpdaterState,
    current: &'a str,
    version: &'a str,
    winning_prefix: Option<&'a str>,
    cfg: &'a UpdaterConfig,
    proxy: Option<&'a Url>,
}

async fn load_or_download_bytes(
    ctx: DownloadContext<'_>,
    update: &mut Update,
    ready_file: &mut Option<PathBuf>,
) -> Result<Vec<u8>, String> {
    if let Some(path) = ready_file.as_ref() {
        let path_clone = path.clone();
        match tokio::task::spawn_blocking(move || std::fs::read(&path_clone)).await {
            Ok(Ok(bytes)) if !bytes.is_empty() => return Ok(bytes),
            _ => {
                remove_cache_file(ready_file.take());
            }
        }
    }
    let current_owned = ctx.current.to_owned();
    let version_owned = ctx.version.to_owned();
    let bytes = download_update_bytes(update, ctx.winning_prefix, ctx.cfg, ctx.proxy, |percent| {
        publish(
            ctx.app,
            ctx.state,
            UpdateStateDto::Downloading {
                current: current_owned.clone(),
                version: version_owned.clone(),
                percent,
            },
        );
    })
    .await?;
    let Some(cache_dir) = update_cache_dir(ctx.app) else {
        return Ok(bytes);
    };
    let ver = ctx.version.to_owned();
    let (bytes, saved) = tokio::task::spawn_blocking(move || {
        let saved = write_update_cache(&cache_dir, &ver, &bytes).ok();
        (bytes, saved)
    })
    .await
    .map_err(|err| format!("写入更新缓存任务异常: {err}"))?;
    if let Some(path) = saved {
        *ready_file = Some(path);
    }
    Ok(bytes)
}
