//! 桌面端更新包原子安装与 macOS `.app` 替换（零 Squirrel.Mac 付费签名依赖，预扫/验签/核验版本后原子替换并拉起新版）。

#[path = "install_verify.rs"]
mod verify;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mesh_updater::{InstallRecord, now_unix_ms};

use crate::local_hub::LocalHub;
use verify::{prescan_tar_archive, verify_bundle_short_version, verify_macos_codesign};

static BACKUP_NONCE: AtomicU64 = AtomicU64::new(0);

/// 校验当前 macOS `.app` 安装路径是否真实目录且可写（仅拦截 App Translocation 与实际只读挂载点，放行可写外置 SSD）。
pub(super) fn check_install_location_writable(
    app_bundle: Option<&Path>,
) -> Result<PathBuf, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_bundle;
        Err("当前平台暂不支持应用内自动更新".into())
    }
    #[cfg(target_os = "macos")]
    {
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
        let meta = std::fs::symlink_metadata(bundle)
            .map_err(|_| format!("未找到当前应用包目录: {}", bundle.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("应用包路径不是真实目录: {}", bundle.display()));
        }
        let Some(parent) = bundle.parent() else {
            return Err("无法确定应用包所在目录".into());
        };
        let probe = tempfile::Builder::new()
            .prefix(".meshagent-write-probe-")
            .tempfile_in(parent)
            .map_err(|err| classify_install_write_error(bundle, &err))?;
        drop(probe);
        Ok(bundle.to_path_buf())
    }
}

#[cfg(target_os = "macos")]
fn classify_install_write_error(bundle: &Path, err: &std::io::Error) -> String {
    let is_rofs = err.kind() == ErrorKind::ReadOnlyFilesystem || err.raw_os_error() == Some(30);
    if is_rofs {
        if bundle.to_string_lossy().starts_with("/Volumes/") {
            return "应用正运行在只读磁盘映像中，请先拖入「应用程序」文件夹后再更新".into();
        }
        return format!("应用安装目录为只读文件系统，无法执行应用内更新: {err}");
    }
    format!("应用安装目录不可写（请确认已放入「应用程序」文件夹）: {err}")
}

/// 在更新闸门保护下执行：预扫并解压验签归档 → 核验版本与签名 → 原子替换 `.app` → 按策略停/保留内嵌 Hub → 写防循环记录。
pub(super) async fn execute_archive_install(
    local_hub: &LocalHub,
    app_data_dir: &Path,
    app_bundle: &Path,
    archive_path: &Path,
    current: &str,
    version: &str,
    preserve_running_hub: bool,
) -> Result<(), String> {
    let gate = local_hub.enter_update_gate_for(preserve_running_hub);
    let stop_plan = if preserve_running_hub {
        None
    } else {
        Some(local_hub.prepare_embedded_stop().await)
    };

    let bundle = app_bundle.to_path_buf();
    let archive = archive_path.to_path_buf();
    let extract_res = tokio::task::spawn_blocking({
        let expected_version = version.to_owned();
        move || extract_and_swap_macos_app(&archive, &bundle, &expected_version, true)
    })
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

/// 将已通过 minisign 验签的 `.app.tar.gz` 预扫后解压到同目录暂存目录，
/// 核验 `Info.plist` 版本与 `codesign` 完整性后，用带随机 nonce 的备份路径原子替换现有 `.app`。
fn extract_and_swap_macos_app(
    archive_path: &Path,
    target_app: &Path,
    expected_version: &str,
    check_codesign: bool,
) -> Result<(), String> {
    let target_meta = std::fs::symlink_metadata(target_app)
        .map_err(|err| format!("读取当前应用包元数据失败: {err}"))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err("当前应用包路径不是真实目录，已拒绝替换".into());
    }
    let parent = target_app
        .parent()
        .ok_or_else(|| "无法确定应用所在目录".to_owned())?;
    prescan_tar_archive(archive_path)?;

    let staging = tempfile::Builder::new()
        .prefix(".meshagent-update-stage-")
        .tempdir_in(parent)
        .map_err(|err| format!("创建更新暂存目录失败: {err}"))?;

    let status = std::process::Command::new("/usr/bin/tar")
        .args(["--no-same-owner", "--no-same-permissions", "-xzf"])
        .arg(archive_path)
        .arg("-C")
        .arg(staging.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|err| format!("调用 tar 解压更新包失败: {err}"))?;
    if !status.success() {
        return Err(format!("解压更新包失败（退出码: {status}）"));
    }

    let extracted_app = find_extracted_app(staging.path())
        .ok_or_else(|| "更新包内未找到有效的 .app 应用目录".to_owned())?;
    verify_bundle_short_version(&extracted_app, expected_version)?;
    if check_codesign {
        verify_macos_codesign(&extracted_app)?;
    }

    let backup_path = pick_unique_backup_path(parent)?;
    std::fs::rename(target_app, &backup_path).map_err(|err| format!("备份旧版应用失败: {err}"))?;
    if let Err(err) = std::fs::rename(&extracted_app, target_app) {
        return Err(match std::fs::rename(&backup_path, target_app) {
            Ok(()) => format!("替换新版应用失败（已回滚旧版）: {err}"),
            Err(rollback_err) => format!(
                "替换新版应用失败（{err}），且回滚旧版失败（{rollback_err}），旧版保留在 {}",
                backup_path.display()
            ),
        });
    }
    let _ = std::fs::remove_dir_all(&backup_path);
    Ok(())
}

fn pick_unique_backup_path(parent: &Path) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| d.subsec_nanos() as u64);
    for _ in 0..16 {
        let nonce = seed.wrapping_add(BACKUP_NONCE.fetch_add(1, Ordering::Relaxed));
        let candidate = parent.join(format!(".meshagent-backup-{pid}-{nonce}.app"));
        match std::fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(err) => return Err(format!("检查旧版备份路径失败: {err}")),
        }
    }
    Err("无法生成唯一的旧版应用备份路径".into())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn find_extracted_app(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("MeshAgent.app");
    if is_real_dir(&direct) {
        return Some(direct);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_real_dir(&path)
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

    fn test_plist(version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key>
  <string>dev.meshagent.test</string>
  <key>CFBundleExecutable</key>
  <string>mesh-test</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
</dict></plist>"#
        )
    }

    fn make_test_archive(
        root: &Path,
        ver_txt: &str,
        plist_xml: Option<&str>,
    ) -> std::io::Result<PathBuf> {
        let src_dir = tempfile::tempdir()?;
        let new_app = src_dir.path().join("MeshAgent.app");
        std::fs::create_dir_all(new_app.join("Contents"))?;
        std::fs::write(new_app.join("Contents/ver.txt"), ver_txt)?;
        if let Some(xml) = plist_xml {
            std::fs::write(new_app.join("Contents/Info.plist"), xml)?;
        }
        let archive = root.join(format!("MeshAgent-{ver_txt}.app.tar.gz"));
        let status = std::process::Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(src_dir.path())
            .arg("MeshAgent.app")
            .status()?;
        assert!(status.success());
        Ok(archive)
    }

    #[test]
    fn writable_check_rejects_translocation_symlink_and_only_readonly_volumes()
    -> std::io::Result<()> {
        #[cfg(not(target_os = "macos"))]
        {
            assert!(
                check_install_location_writable(None).is_err_and(|err| err.contains("暂不支持"))
            );
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            assert!(check_install_location_writable(None).is_err());
            assert!(
                check_install_location_writable(Some(Path::new(
                    "/private/var/folders/x/AppTranslocation/abc/d/MeshAgent.app"
                )))
                .is_err()
            );
            // 只读文件系统错误应精准提示只读磁盘映像。
            let rofs = std::io::Error::from_raw_os_error(30);
            assert!(
                classify_install_write_error(Path::new("/Volumes/MeshAgent/MeshAgent.app"), &rofs)
                    .contains("只读磁盘映像")
            );
            // 真实可写目录（含软链拒绝）。
            let root = tempfile::tempdir()?;
            let app = root.path().join("MeshAgent.app");
            std::fs::create_dir_all(&app)?;
            assert!(check_install_location_writable(Some(&app)).is_ok());
            #[cfg(unix)]
            {
                let link = root.path().join("Link.app");
                std::os::unix::fs::symlink(&app, &link)?;
                assert!(check_install_location_writable(Some(&link)).is_err());
                assert!(find_extracted_app(root.path()).is_some());
            }
            Ok(())
        }
    }

    #[test]
    fn tar_listing_validation_blocks_traversal_hardlinks_devices_and_escaping_symlinks() {
        // 真实 Electron 框架链式软链（Current -> A，Electron Framework -> Versions/Current/...）必须零误杀。
        let valid = "\
drwxr-xr-x  0 0      0           0 Jan  1  1970 MeshAgent.app/
-rwxr-xr-x  0 0      0           2 Jan  1  1970 MeshAgent.app/Contents/MacOS/Mesh Agent
lrwxr-xr-x  0 0      0           0 Jan  1  1970 MeshAgent.app/Contents/Frameworks/A.framework/Versions/Current -> A
lrwxr-xr-x  0 0      0           0 Jan  1  1970 MeshAgent.app/Contents/Frameworks/A.framework/A -> Versions/Current/A";
        assert!(verify::validate_tar_listing(valid).is_ok());
        let valid_gnu = "-rwxr-xr-x root/root 2 2026-01-01 00:00 MeshAgent.app/Contents/Info.plist";
        assert!(verify::validate_tar_listing(valid_gnu).is_ok());

        for bad in [
            "-rw-r--r--  0 0 0 1 Jan  1  1970 /etc/passwd",
            "-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/../../evil",
            "hrw-r--r--  0 0 0 0 Jan  1  1970 MeshAgent.app/h link to MeshAgent.app/a",
            "crw-r--r--  0 0 0 0 Jan  1  1970 MeshAgent.app/devnull",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/bad -> /etc/passwd",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/Contents/bad -> ../../etc/passwd",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/a -> b -> ../../../../etc/passwd",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/a/b/c -> ../..\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/a/b/d -> c/..",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/a/b/d -> c/..\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/a/b/c -> ../..",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/x -> y\nlrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/y -> x",
            "lrwxr-xr-x  0 0 0 0 Jan  1  1970 MeshAgent.app/sub -> a\n-rw-r--r--  0 0 0 1 Jan  1  1970 MeshAgent.app/sub/evil",
        ] {
            assert!(
                verify::validate_tar_listing(bad).is_err(),
                "必须拒绝非法归档条目: {bad}"
            );
        }
    }

    #[test]
    fn extract_and_swap_verifies_plist_and_codesign_and_uses_nonce_backup() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let old_app = root.path().join("MeshAgent.app");
        std::fs::create_dir_all(old_app.join("Contents"))?;
        std::fs::write(old_app.join("Contents/ver.txt"), b"old")?;

        let mismatch = make_test_archive(root.path(), "mismatch", Some(&test_plist("0.10.4")))?;
        assert!(
            extract_and_swap_macos_app(&mismatch, &old_app, "0.10.5", false)
                .is_err_and(|err| err.contains("不一致"))
        );
        assert_eq!(
            std::fs::read_to_string(old_app.join("Contents/ver.txt"))?,
            "old"
        );

        let missing = make_test_archive(root.path(), "missing", None)?;
        assert!(
            extract_and_swap_macos_app(&missing, &old_app, "0.10.5", false)
                .is_err_and(|err| err.contains("Info.plist"))
        );

        let archive = make_test_archive(root.path(), "new", Some(&test_plist("0.10.5")))?;
        #[cfg(target_os = "macos")]
        assert!(
            extract_and_swap_macos_app(&archive, &old_app, "0.10.5", true)
                .is_err_and(|err| err.contains("codesign"))
        );

        extract_and_swap_macos_app(&archive, &old_app, "0.10.5", false)
            .map_err(std::io::Error::other)?;
        assert_eq!(
            std::fs::read_to_string(old_app.join("Contents/ver.txt"))?,
            "new"
        );
        assert_eq!(
            verify::extract_xml_plist_string(&test_plist("0.10.5"), "CFBundleShortVersionString")
                .as_deref(),
            Some("0.10.5")
        );
        let b1 = pick_unique_backup_path(root.path()).map_err(std::io::Error::other)?;
        let b2 = pick_unique_backup_path(root.path()).map_err(std::io::Error::other)?;
        assert_ne!(b1, b2);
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
        std::fs::create_dir_all(new_app.join("Contents/MacOS"))?;
        std::fs::create_dir_all(new_app.join("Contents/Resources"))?;
        std::fs::write(new_app.join("Contents/Resources/ver.txt"), b"0.10.5")?;
        std::fs::write(new_app.join("Contents/Info.plist"), test_plist("0.10.5"))?;
        #[cfg(target_os = "macos")]
        {
            let bin = new_app.join("Contents/MacOS/mesh-test");
            std::fs::copy("/bin/echo", &bin)?;
            let signed = std::process::Command::new("/usr/bin/codesign")
                .args(["-f", "-s", "-"])
                .arg(&new_app)
                .status()?;
            assert!(signed.success());
        }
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
            std::fs::read_to_string(old_app.join("Contents/Resources/ver.txt"))?,
            "0.10.5"
        );
        let rec = mesh_updater::load_install_record_in_dir(Some(data_dir.path()))
            .await
            .ok_or_else(|| std::io::Error::other("install record missing"))?;
        assert!(!rec.resume_local_hub);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn verify_bundle_short_version_rejects_symlink_plist() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let outside = root.path().join("outside.plist");
        std::fs::write(&outside, test_plist("0.10.5"))?;
        let app = root.path().join("MeshAgent.app");
        std::fs::create_dir_all(app.join("Contents"))?;
        std::os::unix::fs::symlink(&outside, app.join("Contents/Info.plist"))?;
        assert!(verify_bundle_short_version(&app, "0.10.5").is_err());
        Ok(())
    }
}
