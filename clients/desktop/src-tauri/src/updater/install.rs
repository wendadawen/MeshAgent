//! 桌面端更新安装包落地执行、安装失败缓存/记录回滚与跨平台内嵌 Hub 停服编排。

use std::path::Path;

use mesh_updater::{InstallRecord, UpdateStateDto, UpdaterConfig, now_unix_ms};
#[cfg(windows)]
use mesh_updater::{load_install_record_in_dir, restore_install_record_in_dir};
use tauri::{AppHandle, Url};
use tauri_plugin_updater::Update;

use super::cache::{
    CachedUpdateFile, cache_downloaded_bytes, read_verified_update_cache, remove_cache_file,
};
use super::{UpdaterState, download_update_bytes, publish};
use crate::local_hub::LocalHub;
#[cfg(any(windows, test))]
use crate::local_hub::StopEmbeddedError;
use crate::tauri_shared::update_cache_dir;

pub(super) struct DownloadContext<'a> {
    pub(super) app: &'a AppHandle,
    pub(super) state: &'a UpdaterState,
    pub(super) current: &'a str,
    pub(super) version: &'a str,
    pub(super) winning_prefix: Option<&'a str>,
    pub(super) cfg: &'a UpdaterConfig,
    pub(super) proxy: Option<&'a Url>,
}

/// 优先读取经 SHA-256 核验的本地预下载缓存，缓存未命中或损坏时流式下载并落盘缓存。
pub(super) async fn load_or_download_bytes(
    ctx: DownloadContext<'_>,
    update: &mut Update,
    ready_file: &mut Option<CachedUpdateFile>,
) -> Result<Vec<u8>, String> {
    if let Some(cached) = ready_file.as_ref() {
        let cached_clone = cached.clone();
        match tokio::task::spawn_blocking(move || read_verified_update_cache(&cached_clone)).await {
            Ok(Some(bytes)) => return Ok(bytes),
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
    let (bytes, saved) = cache_downloaded_bytes(cache_dir, ctx.version.to_owned(), bytes).await;
    finalize_cached_bytes(bytes, saved, ready_file)
}

/// 校验落盘缓存后的内存字节非空：磁盘写缓存失败且内存完整时降级继续安装；
/// 若阻塞任务 `JoinError` 返回空 Vec 则立即失败，绝不把空切片交给安装器。
fn finalize_cached_bytes(
    bytes: Vec<u8>,
    saved: Result<CachedUpdateFile, String>,
    ready_file: &mut Option<CachedUpdateFile>,
) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return match saved {
            Ok(cached) => {
                remove_cache_file(Some(cached));
                Err("下载的更新包内容为空".into())
            }
            Err(err) => Err(err),
        };
    }
    match saved {
        Ok(cached) => *ready_file = Some(cached),
        Err(err) => tracing::warn!(error = %err, "写入更新缓存失败，继续使用内存安装包"),
    }
    Ok(bytes)
}

pub(super) struct InstallParams<'a> {
    pub(super) local_hub: &'a LocalHub,
    pub(super) app_data_dir: Option<&'a Path>,
    pub(super) current: &'a str,
    pub(super) version: &'a str,
}

/// 在更新闸门保护下执行平台覆盖安装、内嵌 Hub 停服与安装记录落盘；
/// 成功时保持闸门锁闭直至进程重启，失败时自动释放闸门、按策略清理或保留缓存并返回可恢复的 `Update` 句柄。
pub(super) async fn execute_platform_install(
    params: InstallParams<'_>,
    update: Update,
    bytes: Vec<u8>,
    ready_file: &mut Option<CachedUpdateFile>,
) -> Result<(), (Option<Box<Update>>, String)> {
    // 停机、安装与重启期间持闸门阻止 mesh_start_local_hub 复活旧版 Hub；失败时自动释放回滚。
    #[cfg(windows)]
    let mut gate = Some(params.local_hub.enter_update_gate());
    #[cfg(not(windows))]
    let gate = Some(params.local_hub.enter_update_gate());
    // 非 Windows 在替换磁盘安装包前先预解析内嵌 Hub 二进制与复用态 PID，避免覆盖后路径失效。
    #[cfg(not(windows))]
    let stop_plan = params.local_hub.prepare_embedded_stop().await;

    #[cfg(windows)]
    let (restored_update, installed) = {
        let stopped = params.local_hub.stop_embedded_for_update().await;
        let resume_local_hub = match &stopped {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => err.stopped_running,
        };
        let record_dir = params.app_data_dir.map(Path::to_path_buf);
        let current_ver = params.current.to_owned();
        let target_ver = params.version.to_owned();
        install_on_windows(
            stopped,
            update,
            |u| async move {
                let prev_record = load_install_record_in_dir(record_dir.as_deref()).await;
                if let Err(err) = InstallRecord::record_attempt_in_dir(
                    record_dir.as_deref(),
                    &current_ver,
                    &target_ver,
                    now_unix_ms(),
                    resume_local_hub,
                )
                .await
                {
                    tracing::warn!(error = %err, "写入更新安装记录失败，继续执行安装");
                }
                let (returned, res) = install_blocking(u, bytes).await;
                if res.is_err() {
                    restore_install_record_in_dir(record_dir.as_deref(), prev_record.as_ref())
                        .await;
                }
                (returned, res)
            },
            || {
                gate.take();
            },
            || params.local_hub.start(),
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
        if !should_keep_cache_after_install_error(&message) {
            remove_cache_file(ready_file.take());
        }
        return Err((restored_update.map(Box::new), message));
    }
    remove_cache_file(ready_file.take());
    #[cfg(not(windows))]
    {
        let stopped = params.local_hub.stop_embedded_with_plan(stop_plan).await;
        let resume_local_hub = match &stopped {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => err.stopped_running,
        };
        if let Err(err) = stopped {
            tracing::warn!("更新已安装，重启前停止内嵌 Hub 失败: {}", err.message);
        }
        if let Err(err) = InstallRecord::record_attempt_in_dir(
            params.app_data_dir,
            params.current,
            params.version,
            now_unix_ms(),
            resume_local_hub,
        )
        .await
        {
            tracing::warn!(error = %err, "写入更新安装记录失败，继续重启");
        }
    }
    if let Some(g) = gate {
        g.commit();
    }
    Ok(())
}

/// 安装失败时默认清理磁盘缓存以防坏包永久锁死重试；仅对明确与安装包完整性无关的只读卷或明确用户取消场景保留缓存。
fn should_keep_cache_after_install_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    message.contains("只读磁盘映像")
        || message.contains("App Translocation")
        || message.contains("用户取消")
        || lower.contains("cancelled by user")
        || lower.contains("canceled by user")
        || lower.contains("user cancelled")
        || lower.contains("user canceled")
        || lower.contains("operation cancelled")
        || lower.contains("operation canceled")
}

async fn install_blocking(update: Update, bytes: Vec<u8>) -> (Option<Update>, Result<(), String>) {
    match tokio::task::spawn_blocking(move || {
        let res = update.install(&bytes).map_err(|err| err.to_string());
        (update, res)
    })
    .await
    {
        Ok((update, res)) => (Some(update), res),
        Err(err) => (None, Err(format!("安装任务异常中止: {err}"))),
    }
}

#[cfg(any(windows, test))]
async fn install_on_windows<T, IFut, RFut>(
    stopped: Result<bool, StopEmbeddedError>,
    update: T,
    install: impl FnOnce(T) -> IFut,
    release_gate: impl FnOnce(),
    restart: impl FnOnce() -> RFut,
) -> (Option<T>, Result<(), String>)
where
    IFut: Future<Output = (Option<T>, Result<(), String>)>,
    RFut: Future<Output = Result<(), String>>,
{
    let stopped = match stopped {
        Ok(stopped) => stopped,
        Err(err) => {
            release_gate();
            let mut message = format!("安装前停止内嵌 Hub 失败: {}", err.message);
            if err.stopped_running
                && let Err(restart_err) = restart().await
            {
                message.push_str(&format!("；恢复内嵌 Hub 失败: {restart_err}"));
            }
            return (Some(update), Err(message));
        }
    };
    let (returned, result) = install(update).await;
    if let Err(err) = result {
        release_gate();
        let mut message = format!("安装更新失败: {err}");
        if stopped && let Err(err) = restart().await {
            message.push_str(&format!("；恢复内嵌 Hub 失败: {err}"));
        }
        return (returned, Err(message));
    }
    (returned, Ok(()))
}

#[cfg(test)]
mod tests {
    use super::{
        CachedUpdateFile, finalize_cached_bytes, install_on_windows,
        should_keep_cache_after_install_error,
    };
    use mesh_updater::{InstallRecord, load_install_record_in_dir, restore_install_record_in_dir};

    #[test]
    fn finalize_cached_bytes_rejects_empty_vec_from_join_error_and_keeps_valid_fallback() {
        let mut ready = None;
        let err = finalize_cached_bytes(Vec::new(), Err("写入更新缓存任务异常".into()), &mut ready);
        assert!(matches!(err, Err(msg) if msg.contains("写入更新缓存任务异常")));
        assert!(ready.is_none());

        let empty_ok = finalize_cached_bytes(
            Vec::new(),
            Ok(CachedUpdateFile {
                path: std::path::PathBuf::from("unused"),
                sha256: [0; 32],
            }),
            &mut ready,
        );
        assert!(empty_ok.is_err());
        assert!(ready.is_none(), "空包错误路径不得污染调用方 ready_file");

        ready = None;
        let fallback = finalize_cached_bytes(b"pkg".to_vec(), Err("磁盘已满".into()), &mut ready);
        assert_eq!(fallback, Ok(b"pkg".to_vec()));
        assert!(ready.is_none());
    }

    #[test]
    fn install_error_cache_policy_clears_corrupt_packages_by_default() {
        assert!(!should_keep_cache_after_install_error("签名校验失败"));
        assert!(!should_keep_cache_after_install_error(
            "invalid gzip archive"
        ));
        assert!(!should_keep_cache_after_install_error("unexpected EOF"));
        assert!(!should_keep_cache_after_install_error(
            "corrupt archive: unzip aborted"
        ));
        assert!(!should_keep_cache_after_install_error(
            "signature verification aborted"
        ));
        assert!(!should_keep_cache_after_install_error(
            "download task canceled"
        ));
        assert!(!should_keep_cache_after_install_error("更新任务已取消"));
        assert!(should_keep_cache_after_install_error(
            "当前应用正从只读磁盘映像（DMG）运行"
        ));
        assert!(should_keep_cache_after_install_error(
            "installation cancelled by user"
        ));
        assert!(should_keep_cache_after_install_error("用户取消安装"));
    }

    #[tokio::test]
    async fn restore_install_record_rolls_back_only_current_attempt() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        // 无历史记录时，失败回滚应清空记录。
        InstallRecord::record_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 1_000, false)
            .await?;
        restore_install_record_in_dir(Some(dir.path()), None).await;
        assert!(load_install_record_in_dir(Some(dir.path())).await.is_none());

        // 存在历史 attempts=1 记录时，本轮递增至 2 后失败应回滚回 attempts=1 且保留原时间戳。
        let prev =
            InstallRecord::record_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 1_000, false)
                .await?;
        let bumped =
            InstallRecord::record_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 2_000, false)
                .await?;
        assert_eq!(bumped.attempts, 2);
        restore_install_record_in_dir(Some(dir.path()), Some(&prev)).await;
        let restored = load_install_record_in_dir(Some(dir.path()))
            .await
            .ok_or("应保留上一轮历史安装记录")?;
        assert_eq!(restored, prev);
        Ok(())
    }

    #[tokio::test]
    async fn windows_install_restores_only_the_hub_stopped_by_this_attempt() {
        use std::cell::Cell;

        for stopped in [false, true] {
            for installed in [false, true] {
                let mut restarted = false;
                let released = Cell::new(false);
                let (pending, result) = install_on_windows(
                    Ok(stopped),
                    "待安装",
                    |u| async move {
                        (
                            Some(u),
                            if installed {
                                Ok(())
                            } else {
                                Err("磁盘不足".into())
                            },
                        )
                    },
                    || {
                        released.set(true);
                    },
                    || async {
                        assert!(released.get(), "恢复 Hub 前必须先释放更新闸门");
                        restarted = true;
                        Ok(())
                    },
                )
                .await;
                assert_eq!(pending, Some("待安装"));
                assert_eq!(released.get(), !installed);
                assert_eq!(restarted, stopped && !installed);
                assert_eq!(result.is_ok(), installed);
            }
        }
        let mut released = false;
        let (_, result) = install_on_windows(
            Ok(true),
            (),
            |u| async move { (Some(u), Err("磁盘不足".into())) },
            || {
                released = true;
            },
            || async { Err("端口占用".into()) },
        )
        .await;
        assert!(released);
        assert!(matches!(result, Err(msg) if msg.contains("磁盘不足") && msg.contains("端口占用")));
        let mut attempted = false;
        let mut released = false;
        let mut restarted = false;
        let (pending, result) = install_on_windows(
            Err(crate::local_hub::StopEmbeddedError {
                stopped_running: false,
                message: "无法停止".into(),
            }),
            "待安装",
            |_| async {
                attempted = true;
                (None, Ok(()))
            },
            || {
                released = true;
            },
            || async {
                restarted = true;
                Ok(())
            },
        )
        .await;
        assert!(result.is_err() && !attempted && released && !restarted);
        assert_eq!(pending, Some("待安装"));

        // 已实际杀死托管 Hub 后因端口超时报错时，Windows 必须释放闸门并尝试恢复 Hub。
        let released_port = std::cell::Cell::new(false);
        let mut restarted_port = false;
        let (pending_port, result_port) = install_on_windows(
            Err(crate::local_hub::StopEmbeddedError {
                stopped_running: true,
                message: "端口超时".into(),
            }),
            "待安装",
            |_| async { (None, Ok(())) },
            || {
                released_port.set(true);
            },
            || async {
                assert!(released_port.get());
                restarted_port = true;
                Ok(())
            },
        )
        .await;
        assert!(result_port.is_err() && released_port.get() && restarted_port);
        assert_eq!(pending_port, Some("待安装"));
    }
}
