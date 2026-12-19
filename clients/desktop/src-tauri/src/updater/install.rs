//! 桌面端更新安装包落地执行、安装失败缓存/记录回滚与 Windows 停服恢复编排。

#[cfg(any(windows, test))]
use std::io::Write;
#[cfg(any(windows, test))]
use std::path::Path;

use mesh_updater::should_probe_next_after_non_newer;
#[cfg(any(windows, test))]
use mesh_updater::{InstallRecord, clear_install_record_in_dir};
use tauri_plugin_updater::Update;

#[cfg(any(windows, test))]
const INSTALL_RECORD_FILE_NAME: &str = "updater-install-record.json";

/// 逐源探测更新清单：镜像源若返回旧版缓存（`Ok(None)`），按 `should_probe_next_after_non_newer` 继续探测后续源与直连，防止陈旧镜像冻结更新。
pub(super) async fn probe_check_attempts<T, F, Fut>(
    attempts: Vec<(Option<String>, bool)>,
    mut probe: F,
) -> Result<(Option<T>, Option<String>), String>
where
    F: FnMut(Option<String>, bool) -> Fut,
    Fut: Future<Output = Result<Option<T>, String>>,
{
    let mut saw_non_newer = false;
    let mut last_error: Option<String> = None;
    for (prefix, use_proxy) in attempts {
        match probe(prefix.clone(), use_proxy).await {
            Ok(Some(found)) => return Ok((Some(found), prefix)),
            Ok(None) => {
                saw_non_newer = true;
                if should_probe_next_after_non_newer(prefix.as_deref()) {
                    tracing::debug!(prefix = ?prefix, "镜像源未返回更新版本，继续探测后续源或直连");
                    continue;
                }
                return Ok((None, prefix));
            }
            Err(err) => {
                tracing::debug!(prefix = ?prefix, error = %err, "检查更新尝试失败");
                last_error = Some(err);
            }
        }
    }
    if saw_non_newer {
        return Ok((None, None));
    }
    Err(last_error.unwrap_or_else(|| "无法连接到更新服务".into()))
}

/// 安装失败时默认清理磁盘缓存以防坏包永久锁死重试；仅对明确与安装包完整性无关的只读卷或用户取消场景保留缓存。
pub(super) fn should_keep_cache_after_install_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    message.contains("只读磁盘映像")
        || message.contains("App Translocation")
        || message.contains("用户取消")
        || message.contains("已取消")
        || lower.contains("cancel")
        || lower.contains("aborted")
}

/// Windows 安装失败时仅回滚本轮尝试计数，恢复安装前的历史 `InstallRecord`，绝不抹掉上一轮假成功留下的防循环计数。
#[cfg(any(windows, test))]
pub(super) async fn restore_install_record_in_dir(
    app_data_dir: Option<&Path>,
    previous: Option<&InstallRecord>,
) {
    let Some(prev) = previous else {
        clear_install_record_in_dir(app_data_dir).await;
        return;
    };
    let Some(dir) = app_data_dir else {
        return;
    };
    let dir = dir.to_path_buf();
    let record = prev.clone();
    let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        tmp.write_all(&bytes)?;
        tmp.flush()?;
        tmp.persist(dir.join(INSTALL_RECORD_FILE_NAME))
            .map_err(|err| err.error)?;
        Ok(())
    })
    .await;
}

pub(super) async fn install_blocking(
    update: Update,
    bytes: Vec<u8>,
) -> (Option<Update>, Result<(), String>) {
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
pub(super) async fn install_on_windows<T, IFut, RFut>(
    stopped: Result<bool, String>,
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
            return (Some(update), Err(format!("安装前停止内嵌 Hub 失败: {err}")));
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
        install_on_windows, probe_check_attempts, restore_install_record_in_dir,
        should_keep_cache_after_install_error,
    };
    use mesh_updater::{load_install_record_in_dir, record_install_attempt_in_dir};

    #[tokio::test]
    async fn stale_mirror_non_newer_probes_next_source_until_direct() -> Result<(), String> {
        let attempts = vec![
            (Some("https://ghfast.top/".into()), false),
            (Some("https://gh-proxy.org/".into()), false),
            (None, false),
        ];
        let mut visited = Vec::new();
        let (found, winner) = probe_check_attempts(attempts.clone(), |prefix, _| {
            visited.push(prefix.clone());
            async move {
                if prefix.is_some() {
                    Ok(None)
                } else {
                    Ok(Some("0.9.0"))
                }
            }
        })
        .await?;
        assert_eq!(found, Some("0.9.0"));
        assert_eq!(winner, None);
        assert_eq!(visited.len(), 3);

        let (none, _) = probe_check_attempts(attempts, |_, _| async { Ok(None::<&str>) }).await?;
        assert_eq!(none, None);
        Ok(())
    }

    #[test]
    fn install_error_cache_policy_clears_corrupt_packages_by_default() {
        assert!(!should_keep_cache_after_install_error("签名校验失败"));
        assert!(!should_keep_cache_after_install_error(
            "invalid gzip archive"
        ));
        assert!(!should_keep_cache_after_install_error("unexpected EOF"));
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
        record_install_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 1_000).await?;
        restore_install_record_in_dir(Some(dir.path()), None).await;
        assert!(load_install_record_in_dir(Some(dir.path())).await.is_none());

        // 存在历史 attempts=1 记录时，本轮递增至 2 后失败应回滚回 attempts=1 且保留原时间戳。
        let prev = record_install_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 1_000).await?;
        let bumped =
            record_install_attempt_in_dir(Some(dir.path()), "0.7.0", "0.8.0", 2_000).await?;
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
        let (pending, result) = install_on_windows(
            Err("无法停止".into()),
            "待安装",
            |_| async {
                attempted = true;
                (None, Ok(()))
            },
            || {
                released = true;
            },
            || async { Ok(()) },
        )
        .await;
        assert!(result.is_err() && !attempted && released);
        assert_eq!(pending, Some("待安装"));
    }
}
