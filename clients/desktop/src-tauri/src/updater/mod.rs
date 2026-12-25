//! 桌面端应用内自动更新薄适配层：复用 `mesh-updater` 状态机、操作互斥锁、配置与资产白名单，
//! 此处仅保留 `tauri-plugin-updater` 下载安装、磁盘缓存与托管 Hub 停机重启。

mod cache;
mod install;
mod schedule;

use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_updater::{
    EMBEDDED_PUBKEY, ProbeOutcome, UpdateStateDto, UpdaterConfig, UpdaterCore, apply_mirror_prefix,
    build_check_attempts, build_download_attempts, desktop_default_endpoint, download_progress_pct,
    is_allowed_endpoint_download, is_same_version, probe_check_attempts, system_proxy_url,
};
pub use schedule::{notify_window_resumed, start_background_scheduler};
use tauri::{AppHandle, Manager, State, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::commands::DesktopState;
use crate::tauri_shared::{
    app_version, load_update_config, publish_update_error, publish_update_state, updater_busy_error,
};
use cache::{CachedUpdateFile, check_install_location_writable, remove_cache_file};
use install::{DownloadContext, InstallParams, execute_platform_install, load_or_download_bytes};

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub struct PendingUpdate {
    update: Update,
    winning_prefix: Option<String>,
    /// 已预下载落盘并带 SHA-256 摘要的更新包句柄（避免整包常驻堆内存与读回坏包）。
    ready_file: Option<CachedUpdateFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingSummary {
    ready: bool,
    version: String,
    notes: Option<String>,
}

impl PendingUpdate {
    pub(crate) fn is_ready_for(&self, version: &str) -> bool {
        is_same_version(&self.update.version, version)
            && self.ready_file.as_ref().is_some_and(|c| c.path.is_file())
    }

    fn summary(&self) -> PendingSummary {
        PendingSummary {
            ready: self.ready_file.as_ref().is_some_and(|c| c.path.is_file()),
            version: self.update.version.clone(),
            notes: release_notes(&self.update),
        }
    }
}

/// 仅当发现新版本或官方源明确确认已是最新时才刷新检查时间戳；陈旧镜像回落时不刷新以便尽快重试。
pub(crate) fn should_record_check_timestamp<T>(outcome: &ProbeOutcome<T>) -> bool {
    matches!(
        outcome,
        ProbeOutcome::Found { .. }
            | ProbeOutcome::UpToDate {
                official_error: None
            }
    )
}

/// 在仅镜像报无更新且官方源失败时，按既有 pending 类型还原 `Ready` 或 `Available` 避免陈旧镜像误清空。
fn restore_state_on_degraded_up_to_date(
    current: String,
    existing: Option<PendingSummary>,
) -> Option<UpdateStateDto> {
    let prev = existing?;
    Some(if prev.ready {
        UpdateStateDto::Ready {
            current,
            version: prev.version,
            notes: prev.notes,
        }
    } else {
        UpdateStateDto::Available {
            current,
            version: prev.version,
            notes: prev.notes,
        }
    })
}

pub(crate) fn release_notes(update: &Update) -> Option<String> {
    update.body.clone().filter(|s| !s.trim().is_empty())
}

pub(crate) fn replace_pending(state: &UpdaterState, next: Option<PendingUpdate>) {
    let keep_path = next
        .as_ref()
        .and_then(|item| item.ready_file.as_ref().map(|c| c.path.clone()));
    if let Some(old) = state.take_pending()
        && old.ready_file.as_ref().map(|c| &c.path) != keep_path.as_ref()
    {
        remove_cache_file(old.ready_file);
    }
    state.set_pending(next);
}

/// 桌面端更新状态容器（直接别名 `mesh_updater::UpdaterCore`）。
pub type UpdaterState = UpdaterCore<PendingUpdate>;

pub(crate) fn publish(
    app: &AppHandle,
    state: &UpdaterState,
    next: UpdateStateDto,
) -> UpdateStateDto {
    publish_update_state(app, state, next)
}

crate::tauri_shared::define_shared_updater_commands!(UpdaterState);

fn fail(
    app: &AppHandle,
    state: &UpdaterState,
    current: String,
    code: ErrorCode,
    message: String,
) -> ErrorPayload {
    publish_update_error(app, state, current, code, message)
}

/// 从 `mesh-updater` 单一真源读取桌面端默认更新清单地址（支持 `MESHAGENT_GITHUB_REPO` 构建期覆盖）。
pub(crate) fn configured_endpoints() -> Vec<Url> {
    desktop_default_endpoint().ok().into_iter().collect()
}

pub(crate) fn is_configured() -> bool {
    !EMBEDDED_PUBKEY.is_empty() && !configured_endpoints().is_empty()
}

pub(crate) async fn check_sources(
    app: &AppHandle,
    base_endpoints: &[Url],
    cfg: &UpdaterConfig,
    proxy: Option<&Url>,
) -> Result<ProbeOutcome<Update>, String> {
    let attempts = build_check_attempts(cfg, proxy.is_some());
    probe_check_attempts(attempts, |prefix, use_proxy| async move {
        let active_proxy = use_proxy.then_some(proxy).flatten();
        try_check_source(app, base_endpoints, prefix.as_deref(), active_proxy).await
    })
    .await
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
                    if let Some(percent) = total.and_then(|t| download_progress_pct(downloaded, t))
                        && percent != last_percent
                    {
                        last_percent = percent;
                        emit_progress(percent);
                    }
                },
                || {},
            )
            .await
        {
            Ok(bytes) if bytes.is_empty() => {
                tracing::warn!("更新包下载返回空内容，切换下一个地址");
                last_error = Some("下载的更新包内容为空".into());
            }
            Ok(bytes) => {
                update.download_url = original_url;
                return Ok(bytes);
            }
            Err(err) => {
                tracing::warn!(error = %err, "更新包下载尝试失败，切换下一个地址");
                last_error = Some(err.to_string());
            }
        }
    }
    update.download_url = original_url;
    Err(last_error.unwrap_or_else(|| "下载更新包失败".into()))
}

async fn try_check_source(
    app: &AppHandle,
    base_endpoints: &[Url],
    prefix: Option<&str>,
    proxy: Option<&Url>,
) -> Result<Option<Update>, String> {
    let mut builder = app
        .updater_builder()
        .pubkey(EMBEDDED_PUBKEY)
        .timeout(DOWNLOAD_TIMEOUT);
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
pub async fn mesh_update_check(
    app: AppHandle,
    state: State<'_, UpdaterState>,
) -> Result<UpdateStateDto, ErrorPayload> {
    let current = app_version(&app);
    if !is_configured() {
        return Ok(publish(
            &app,
            &state,
            UpdateStateDto::Error {
                current,
                message: "当前构建未配置更新公钥或地址".into(),
            },
        ));
    }
    // 抢占后台静默任务并有界等待操作锁，超时返回明确忙态错误而不静默吞点击。
    let Some(_guard) = schedule::acquire_manual_operation(&app, &state).await else {
        return Err(updater_busy_error());
    };
    let existing_pending = state.with_pending(|p| p.map(PendingUpdate::summary));
    publish(
        &app,
        &state,
        UpdateStateDto::Checking {
            current: current.clone(),
        },
    );

    let cfg = load_update_config(&app).await;
    let proxy = system_proxy_url();
    let base_endpoints = configured_endpoints();
    let outcome = match check_sources(&app, &base_endpoints, &cfg, proxy.as_ref()).await {
        Ok(res) => {
            if should_record_check_timestamp(&res) {
                schedule::mark_checked(&app);
            }
            res
        }
        Err(raw) => {
            // 离线或网络临时失败时，若磁盘已有就绪安装包，恢复 Ready 态而不破坏可安装状态。
            if let Some(prev) = existing_pending.filter(|p| p.ready) {
                return Ok(publish(
                    &app,
                    &state,
                    UpdateStateDto::Ready {
                        current,
                        version: prev.version,
                        notes: prev.notes,
                    },
                ));
            }
            // 切入 Error 态前同步清空 pending，保持状态机与待安装句柄严格一致。
            replace_pending(&state, None);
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
    let (update, winning_prefix) = match outcome {
        ProbeOutcome::Found {
            release,
            winning_prefix,
        } => (release, winning_prefix),
        ProbeOutcome::UpToDate { official_error } => {
            // 若仅镜像返回无更新且官方源探测失败，保留已验证的 Ready 或 Available 避免陈旧镜像误清空。
            if official_error.is_some()
                && let Some(restored) =
                    restore_state_on_degraded_up_to_date(current.clone(), existing_pending)
            {
                return Ok(publish(&app, &state, restored));
            }
            replace_pending(&state, None);
            return Ok(publish(&app, &state, UpdateStateDto::UpToDate { current }));
        }
    };

    let version = update.version.clone();
    let notes = release_notes(&update);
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
    replace_pending(
        &state,
        Some(PendingUpdate {
            update,
            winning_prefix,
            ready_file: None,
        }),
    );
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
    let Some(_guard) = schedule::acquire_manual_operation(&app, &state).await else {
        return Err(updater_busy_error());
    };
    let current = app_version(&app);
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
    let restore = |mut u: Update, cached: Option<CachedUpdateFile>| {
        u.download_url = original_url.clone();
        state.set_pending(Some(PendingUpdate {
            update: u,
            winning_prefix: winning_prefix.clone(),
            ready_file: cached,
        }));
    };
    if let Err(msg) = check_install_location_writable().await {
        restore(update, ready_file);
        return Err(fail(&app, &state, current, ErrorCode::Storage, msg));
    }
    let base_endpoints = configured_endpoints();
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
    let cfg = load_update_config(&app).await;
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
    if let Err((restored_update, message)) = execute_platform_install(
        InstallParams {
            local_hub: &desktop.local_hub,
            app_data_dir: dir.as_deref(),
            current: &current,
            version: &version,
        },
        update,
        bytes,
        &mut ready_file,
    )
    .await
    {
        if let Some(u) = restored_update {
            restore(*u, ready_file);
        }
        return Err(fail(&app, &state, current, ErrorCode::Storage, message));
    }
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tauri_conf_pubkey_matches_shared_updater_single_source() -> Result<(), String> {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../../tauri.conf.json"))
            .map_err(|e| e.to_string())?;
        let pubkey = conf["plugins"]["updater"]["pubkey"]
            .as_str()
            .ok_or("tauri.conf.json 缺少 plugins.updater.pubkey")?;
        assert_eq!(pubkey, EMBEDDED_PUBKEY);
        assert!(conf["plugins"]["updater"].get("endpoints").is_none());
        assert!(is_configured());
        Ok(())
    }

    #[test]
    fn degraded_up_to_date_skips_timestamp_and_preserves_available_or_ready() {
        assert!(should_record_check_timestamp(&ProbeOutcome::Found {
            release: (),
            winning_prefix: None,
        }));
        assert!(should_record_check_timestamp::<()>(
            &ProbeOutcome::UpToDate {
                official_error: None,
            }
        ));
        assert!(!should_record_check_timestamp::<()>(
            &ProbeOutcome::UpToDate {
                official_error: Some("timeout".into()),
            }
        ));

        let avail = restore_state_on_degraded_up_to_date(
            "0.8.0".into(),
            Some(PendingSummary {
                ready: false,
                version: "0.9.0".into(),
                notes: Some("n".into()),
            }),
        );
        assert!(matches!(
            avail,
            Some(UpdateStateDto::Available { ref version, .. }) if version == "0.9.0"
        ));
        let ready = restore_state_on_degraded_up_to_date(
            "0.8.0".into(),
            Some(PendingSummary {
                ready: true,
                version: "0.9.0".into(),
                notes: None,
            }),
        );
        assert!(matches!(
            ready,
            Some(UpdateStateDto::Ready { ref version, .. }) if version == "0.9.0"
        ));
        assert!(restore_state_on_degraded_up_to_date("0.8.0".into(), None).is_none());
    }
}
