//! 桌面端更新包磁盘缓存与 macOS 只读卷前置检测。
//!
//! 预下载的更新包统一落盘至 `app_cache_dir()/updates/`，避免数十 MB 字节长期常驻堆内存；
//! macOS 在预下载与安装前前置检测 App Translocation 与只读 DMG 卷，提前给出明确引导。

use std::io::Write;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

const CACHE_SUBDIR: &str = "updates";
const EROFS_RAW_CODE: i32 = 30;

/// 构造某版本更新包在缓存目录中的落盘路径。
pub(crate) fn update_cache_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join(CACHE_SUBDIR))
}

fn sanitize_version(version: &str) -> String {
    let clean: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "latest".into()
    } else {
        clean
    }
}

/// 将更新包字节原子写入缓存目录，返回落盘路径。
pub(crate) fn write_update_cache(
    cache_dir: &Path,
    version: &str,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(cache_dir)?;
    let target = cache_dir.join(format!("mesh-update-{}.bin", sanitize_version(version)));
    let mut tmp = tempfile::NamedTempFile::new_in(cache_dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(&target).map_err(|err| err.error)?;
    Ok(target)
}

/// 启动时清理历史遗留的缓存更新包，避免磁盘无限膨胀。
pub(crate) fn cleanup_stale_update_cache(app: &AppHandle) {
    let Some(dir) = update_cache_dir(app) else {
        return;
    };
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    });
}

/// 异步删除指定缓存文件（忽略缺失或清理失败）。
pub(crate) fn remove_cache_file(path: Option<PathBuf>) {
    let Some(path) = path else {
        return;
    };
    let _ = std::fs::remove_file(path);
}

/// 检测当前应用是否位于不可原地更新的只读卷（macOS DMG 只读镜像或 App Translocation）。
pub(crate) fn check_install_location_writable() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let Ok(exe) = std::env::current_exe() else {
            return Ok(());
        };
        if let Some(msg) = detect_macos_readonly_bundle(&exe, probe_dir_not_readonly) {
            return Err(msg);
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn probe_dir_not_readonly(dir: &Path) -> std::io::Result<()> {
    let _tmp = tempfile::NamedTempFile::new_in(dir)?;
    Ok(())
}

/// 纯函数判定 macOS `.app` 路径是否处于 App Translocation 或只读卷（便于跨平台单测）。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn detect_macos_readonly_bundle(
    exe_path: &Path,
    probe_writable: impl Fn(&Path) -> std::io::Result<()>,
) -> Option<String> {
    let raw = exe_path.to_string_lossy();
    if raw.contains("/AppTranslocation/") {
        return Some(
            "当前应用正运行在 macOS 安全隔离路径（App Translocation），无法原地覆盖更新。请先退出应用并将 MeshAgent 拖入「应用程序」文件夹后重新打开。".into(),
        );
    }
    let bundle_dir = exe_path.ancestors().find(|p| {
        p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    })?;
    let probe_dir = bundle_dir.parent().unwrap_or(bundle_dir);
    if let Err(err) = probe_writable(probe_dir)
        && is_readonly_fs_error(&err)
    {
        return Some(
            "当前应用正从只读磁盘映像（DMG）运行，无法自动更新。请先退出应用并将 MeshAgent 拖入「应用程序」文件夹后重新打开。".into(),
        );
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn is_readonly_fs_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ReadOnlyFilesystem
        || err.raw_os_error() == Some(EROFS_RAW_CODE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_cache_and_sanitize_version() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = write_update_cache(dir.path(), "v0.8.0/rc+1", b"payload")?;
        assert!(path.starts_with(dir.path()));
        assert_eq!(std::fs::read(&path)?, b"payload");
        remove_cache_file(Some(path.clone()));
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn detects_app_translocation_and_readonly_dmg_without_blocking_applications() {
        let translocated = Path::new(
            "/private/var/folders/xx/T/AppTranslocation/ABCD/d/MeshAgent.app/Contents/MacOS/mesh-desktop",
        );
        let msg = detect_macos_readonly_bundle(translocated, |_| Ok(()));
        assert!(msg.is_some_and(|m| m.contains("App Translocation")));

        let dmg = Path::new("/Volumes/MeshAgent/MeshAgent.app/Contents/MacOS/mesh-desktop");
        let dmg_msg = detect_macos_readonly_bundle(dmg, |_| {
            Err(std::io::Error::from_raw_os_error(EROFS_RAW_CODE))
        });
        assert!(dmg_msg.is_some_and(|m| m.contains("只读磁盘映像")));

        // /Applications 若报权限不足（需管理员提权），不应误判为只读卷。
        let apps = Path::new("/Applications/MeshAgent.app/Contents/MacOS/mesh-desktop");
        let apps_msg = detect_macos_readonly_bundle(apps, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "EACCES",
            ))
        });
        assert!(apps_msg.is_none());

        // 非 .app 调试二进制不误报。
        let dev = Path::new("/tmp/target/debug/mesh-desktop");
        assert!(
            detect_macos_readonly_bundle(dev, |_| {
                Err(std::io::Error::from_raw_os_error(EROFS_RAW_CODE))
            })
            .is_none()
        );
    }
}
