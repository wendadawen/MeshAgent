//! 桌面端更新包原子安装与 macOS `.app` 替换（零 Squirrel.Mac 付费签名依赖，流式校验后原子替换并拉起新版）。

use std::path::{Path, PathBuf};

use mesh_updater::{InstallRecord, now_unix_ms};

use crate::local_hub::LocalHub;

/// 校验当前 macOS `.app` 安装路径是否可写，明确拦截只读 DMG 与 App Translocation。
pub(super) fn check_install_location_writable(
    app_bundle: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(bundle) = app_bundle else {
        return Err("当前以开发模式运行，无法执行应用内覆盖更新".into());
    };
    let text = bundle.to_string_lossy();
    if text.contains("/AppTranslocation/") {
        return Err(
            "应用正运行在 macOS App Translocation 隔离目录，请先拖入「应用程序」文件夹后再更新"
                .into(),
        );
    }
    if text.starts_with("/Volumes/") {
        return Err("应用正运行在只读磁盘映像中，请先拖入「应用程序」文件夹后再更新".into());
    }
    if !bundle.is_dir() {
        return Err(format!("未找到当前应用包目录: {}", bundle.display()));
    }
    let Some(parent) = bundle.parent() else {
        return Err("无法确定应用包所在目录".into());
    };
    let probe = tempfile::Builder::new()
        .prefix(".meshagent-write-probe-")
        .tempfile_in(parent)
        .map_err(|err| format!("应用安装目录不可写（请确认已放入「应用程序」文件夹）: {err}"))?;
    drop(probe);
    Ok(bundle.to_path_buf())
}

/// 在更新闸门保护下执行：解压验签归档 → 原子替换 `.app` → 按策略停/保留内嵌 Hub → 写安装防循环记录。
///
/// 当 `preserve_running_hub` 为 `true`（本机有任务运行且新旧协议兼容）时，仅原子替换磁盘 `.app`
/// 并跳过停止正在运行的旧 `mesh-server`，让新版桌面壳重启后继续无感连回原 Hub，待空闲再平滑切新。
pub(super) async fn execute_archive_install(
    local_hub: &LocalHub,
    app_data_dir: &Path,
    app_bundle: &Path,
    archive_path: &Path,
    current: &str,
    version: &str,
    preserve_running_hub: bool,
) -> Result<(), String> {
    let gate = local_hub.enter_update_gate();
    let stop_plan = if preserve_running_hub {
        None
    } else {
        Some(local_hub.prepare_embedded_stop().await)
    };

    let bundle = app_bundle.to_path_buf();
    let archive = archive_path.to_path_buf();
    let extract_res =
        tokio::task::spawn_blocking(move || extract_and_swap_macos_app(&archive, &bundle))
            .await
            .map_err(|err| format!("安装任务异常中止: {err}"))?;

    if let Err(err) = extract_res {
        drop(gate);
        return Err(err);
    }

    let resume_local_hub = if let Some(plan) = stop_plan {
        let stopped = local_hub.stop_embedded_with_plan(plan).await;
        let resume = match &stopped {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => err.stopped_running,
        };
        if let Err(err) = stopped {
            tracing::warn!("更新已安装，重启前停止内嵌 Hub 失败: {}", err.message);
        }
        resume
    } else {
        tracing::info!(
            from = current,
            to = version,
            "检测到本机 Hub 正忙且协议兼容，已跳过停服并保留后台任务继续运行"
        );
        false
    };
    if let Err(err) = InstallRecord::record_attempt_in_dir(
        Some(app_data_dir),
        current,
        version,
        now_unix_ms(),
        resume_local_hub,
    )
    .await
    {
        tracing::warn!(error = %err, "写入更新安装记录失败，继续重启");
    }
    gate.commit();
    Ok(())
}

/// 将已通过 minisign 验签的 `.app.tar.gz` 解压到同目录临时暂存目录并原子替换现有 `.app`。
fn extract_and_swap_macos_app(archive_path: &Path, target_app: &Path) -> Result<(), String> {
    let parent = target_app
        .parent()
        .ok_or_else(|| "无法确定应用所在目录".to_owned())?;
    let staging = tempfile::Builder::new()
        .prefix(".meshagent-update-stage-")
        .tempdir_in(parent)
        .map_err(|err| format!("创建更新暂存目录失败: {err}"))?;

    let status = std::process::Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging.path())
        .status()
        .map_err(|err| format!("调用 tar 解压更新包失败: {err}"))?;
    if !status.success() {
        return Err(format!("解压更新包失败（退出码: {status}）"));
    }

    let extracted_app = find_extracted_app(staging.path())
        .ok_or_else(|| "更新包内未找到有效的 .app 应用目录".to_owned())?;

    let backup_path = parent.join(format!(".meshagent-backup-{}.app", std::process::id()));
    if backup_path.exists() {
        let _ = std::fs::remove_dir_all(&backup_path);
    }

    std::fs::rename(target_app, &backup_path).map_err(|err| format!("备份旧版应用失败: {err}"))?;
    if let Err(err) = std::fs::rename(&extracted_app, target_app) {
        // 替换失败时立即回滚旧版应用，确保桌面端不会损坏。
        let _ = std::fs::rename(&backup_path, target_app);
        return Err(format!("替换新版应用失败（已回滚旧版）: {err}"));
    }
    let _ = std::fs::remove_dir_all(&backup_path);
    Ok(())
}

fn find_extracted_app(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("MeshAgent.app");
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_check_rejects_dmg_and_translocation() {
        assert!(check_install_location_writable(None).is_err());
        assert!(
            check_install_location_writable(Some(Path::new("/Volumes/MeshAgent/MeshAgent.app")))
                .is_err()
        );
        assert!(
            check_install_location_writable(Some(Path::new(
                "/private/var/folders/x/AppTranslocation/abc/d/MeshAgent.app"
            )))
            .is_err()
        );
    }

    #[test]
    fn extract_and_swap_replaces_app_atomically() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let old_app = root.path().join("MeshAgent.app");
        std::fs::create_dir_all(old_app.join("Contents"))?;
        std::fs::write(old_app.join("Contents/ver.txt"), b"old")?;

        let src_dir = tempfile::tempdir()?;
        let new_app = src_dir.path().join("MeshAgent.app");
        std::fs::create_dir_all(new_app.join("Contents"))?;
        std::fs::write(new_app.join("Contents/ver.txt"), b"new")?;

        let archive = root.path().join("MeshAgent.app.tar.gz");
        let status = std::process::Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(src_dir.path())
            .arg("MeshAgent.app")
            .status()?;
        assert!(status.success());

        extract_and_swap_macos_app(&archive, &old_app).map_err(std::io::Error::other)?;
        assert_eq!(
            std::fs::read_to_string(old_app.join("Contents/ver.txt"))?,
            "new"
        );
        Ok(())
    }

    #[tokio::test]
    async fn execute_archive_install_preserve_hub_skips_stop_and_sets_resume_false()
    -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let data_dir = tempfile::tempdir()?;
        let old_app = root.path().join("MeshAgent.app");
        std::fs::create_dir_all(old_app.join("Contents"))?;
        std::fs::write(old_app.join("Contents/ver.txt"), b"0.10.4")?;

        let src_dir = tempfile::tempdir()?;
        let new_app = src_dir.path().join("MeshAgent.app");
        std::fs::create_dir_all(new_app.join("Contents"))?;
        std::fs::write(new_app.join("Contents/ver.txt"), b"0.10.5")?;

        let archive = root.path().join("MeshAgent.app.tar.gz");
        let status = std::process::Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(src_dir.path())
            .arg("MeshAgent.app")
            .status()?;
        assert!(status.success());

        let hub = LocalHub::with_options(crate::local_hub::LocalHubOptions {
            data_dir: Some(data_dir.path().to_path_buf()),
            ..Default::default()
        });
        execute_archive_install(
            &hub,
            data_dir.path(),
            &old_app,
            &archive,
            "0.10.4",
            "0.10.5",
            true,
        )
        .await
        .map_err(std::io::Error::other)?;

        assert_eq!(
            std::fs::read_to_string(old_app.join("Contents/ver.txt"))?,
            "0.10.5"
        );
        let rec = mesh_updater::load_install_record_in_dir(Some(data_dir.path()))
            .await
            .expect("install record written");
        assert!(
            !rec.resume_local_hub,
            "保留运行中 Hub 时不得标记重启后重拉 Hub"
        );
        Ok(())
    }
}
