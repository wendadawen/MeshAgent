//! 桌面端更新包磁盘缓存与 macOS 只读卷前置检测。
//!
//! 预下载的更新包统一落盘至 `app_cache_dir()/updates/`，避免数十 MB 字节长期常驻堆内存；
//! macOS 在预下载与安装前前置检测 App Translocation 与只读 DMG 卷，提前给出明确引导。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use super::UpdaterState;
use crate::tauri_shared::update_cache_dir;

#[cfg(any(target_os = "macos", test))]
const EROFS_RAW_CODE: i32 = 30;

/// 已落盘并记录 SHA-256 摘要的预下载更新包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedUpdateFile {
    pub(crate) path: PathBuf,
    pub(crate) sha256: [u8; 32],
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

/// 将更新包字节原子写入缓存目录并记录 SHA-256 摘要，返回落盘句柄（防御性拒绝空切片）。
pub(crate) fn write_update_cache(
    cache_dir: &Path,
    version: &str,
    bytes: &[u8],
) -> std::io::Result<CachedUpdateFile> {
    if bytes.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "更新包内容为空",
        ));
    }
    std::fs::create_dir_all(cache_dir)?;
    let target = cache_dir.join(format!("mesh-update-{}.bin", sanitize_version(version)));
    let sha256: [u8; 32] = Sha256::digest(bytes).into();
    let mut tmp = tempfile::NamedTempFile::new_in(cache_dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(&target).map_err(|err| err.error)?;
    Ok(CachedUpdateFile {
        path: target,
        sha256,
    })
}

/// 在阻塞线程池中将已下载的更新包字节写入磁盘缓存并返回原字节与缓存句柄。
pub(crate) async fn cache_downloaded_bytes(
    cache_dir: PathBuf,
    version: String,
    bytes: Vec<u8>,
) -> (Vec<u8>, Result<CachedUpdateFile, String>) {
    let bytes_for_hash = bytes;
    let res = tokio::task::spawn_blocking(move || {
        let saved = write_update_cache(&cache_dir, &version, &bytes_for_hash)
            .map_err(|err| format!("写入更新缓存失败: {err}"));
        (bytes_for_hash, saved)
    })
    .await;
    match res {
        Ok(pair) => pair,
        Err(err) => (Vec::new(), Err(format!("写入更新缓存任务异常: {err}"))),
    }
}

/// 读取已落盘缓存并强制核验 SHA-256；文件损坏或摘要不匹配时立即删盘并返回 `None`。
pub(crate) fn read_verified_update_cache(cached: &CachedUpdateFile) -> Option<Vec<u8>> {
    let bytes = std::fs::read(&cached.path).ok()?;
    if bytes.is_empty() {
        let _ = std::fs::remove_file(&cached.path);
        return None;
    }
    let actual: [u8; 32] = Sha256::digest(&bytes).into();
    if actual != cached.sha256 {
        tracing::warn!(path = %cached.path.display(), "更新缓存文件 SHA-256 校验失败，已清理重下");
        let _ = std::fs::remove_file(&cached.path);
        return None;
    }
    Some(bytes)
}

/// 启动时异步清理历史遗留的缓存更新包：不抢占更新操作锁，仅删除启动前既有且非当前在途缓存的文件，
/// 避免冷启动期间阻塞或误拒用户手动检查与安装操作。
pub(crate) fn cleanup_stale_update_cache(app: &AppHandle) {
    let Some(dir) = update_cache_dir(app) else {
        return;
    };
    let cutoff = SystemTime::now();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let keep_path = app.try_state::<UpdaterState>().and_then(|state| {
            state.with_pending(|pending| {
                pending.and_then(|item| item.ready_file.as_ref().map(|c| c.path.clone()))
            })
        });
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_stale_files_in_dir(&dir, keep_path.as_deref(), cutoff);
        })
        .await;
    });
}

fn cleanup_stale_files_in_dir(dir: &Path, keep_path: Option<&Path>, cutoff: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if keep_path.is_some_and(|keep| keep == path) {
            continue;
        }
        let is_stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|mtime| mtime <= cutoff);
        if is_stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 删除指定缓存文件（忽略缺失或清理失败）。
pub(crate) fn remove_cache_file(cached: Option<CachedUpdateFile>) {
    let Some(cached) = cached else {
        return;
    };
    let _ = std::fs::remove_file(cached.path);
}

/// 异步检测当前应用是否位于不可原地更新的只读卷（macOS DMG 只读镜像或 App Translocation）。
/// 将同步磁盘探针放入阻塞线程池，避免占用 Tokio 异步工作线程。
pub(crate) async fn check_install_location_writable() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(check_install_location_writable_blocking)
            .await
            .unwrap_or(Ok(()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn check_install_location_writable_blocking() -> Result<(), String> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(());
    };
    if let Some(msg) = detect_macos_readonly_bundle(&exe, probe_dir_not_readonly) {
        return Err(msg);
    }
    Ok(())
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
    fn write_cache_verifies_sha256_and_evicts_corrupted_file() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = write_update_cache(dir.path(), "v0.8.0", b"");
        assert!(matches!(
            empty,
            Err(ref err) if err.kind() == std::io::ErrorKind::InvalidInput
        ));
        let cached = write_update_cache(dir.path(), "v0.8.0/rc+1", b"payload")?;
        assert!(cached.path.starts_with(dir.path()));
        assert_eq!(
            read_verified_update_cache(&cached),
            Some(b"payload".to_vec())
        );

        // 磁盘缓存遭篡改或截断时必须校验失败并删除坏文件。
        std::fs::write(&cached.path, b"corrupted")?;
        assert_eq!(read_verified_update_cache(&cached), None);
        assert!(!cached.path.exists());
        Ok(())
    }

    #[test]
    fn cleanup_stale_files_keeps_active_and_newer_files() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let stale = dir.path().join("mesh-update-0.7.0.bin");
        let active = dir.path().join("mesh-update-0.8.0.bin");
        std::fs::write(&stale, b"old")?;
        std::fs::write(&active, b"active")?;
        let cutoff = SystemTime::now() + std::time::Duration::from_secs(60);

        cleanup_stale_files_in_dir(dir.path(), Some(&active), cutoff);
        assert!(!stale.exists(), "过期文件应被清理");
        assert!(active.exists(), "当前在途缓存必须保留");

        // 新于 cutoff 的文件不得被误删。
        let fresh = dir.path().join("mesh-update-0.9.0.bin");
        std::fs::write(&fresh, b"fresh")?;
        let past_cutoff = SystemTime::UNIX_EPOCH;
        cleanup_stale_files_in_dir(dir.path(), None, past_cutoff);
        assert!(fresh.exists(), "启动后新写入缓存不得被误删");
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
