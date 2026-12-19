//! 私有文件权限工具：
//! - 所有私密文件写入均采用「唯一 `0o600` 临时文件 + `sync_all` + 原子 `rename` + 目录 fsync」。

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::Path;

use uuid::Uuid;

use crate::storage::traits::StoreError;

/// 数据目录单实例独占锁文件名（禁止多个 Hub 实例并发读写同一数据库与会话状态）。
pub const HUB_LOCK_FILE: &str = "hub.lock";

/// 数据目录单实例独占文件锁句柄；释放时显式解锁并关闭句柄，不删除锁文件以避免 Unix `flock` inode 竞态。
pub(crate) struct DataDirLock {
    file: File,
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// 在打开 SQLite 之前对 `<data_dir>/hub.lock` 获取非阻塞独占文件锁，阻止双实例破坏在运会话。
pub(crate) fn acquire_data_dir_lock(data_dir: &Path) -> Result<DataDirLock, String> {
    ensure_private_dir(data_dir).map_err(|err| err.to_string())?;
    let lock_path = data_dir.join(HUB_LOCK_FILE);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&lock_path)
        .map_err(|err| format!("打开数据目录实例锁失败（{}）: {err}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = tighten_private_file(&lock_path);
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(DataDirLock { file })
        }
        Err(TryLockError::WouldBlock) => Err(format!(
            "数据目录已被另一个 Hub 实例占用（{}），请勿在同一目录重复启动",
            lock_path.display()
        )),
        Err(TryLockError::Error(err)) => Err(format!(
            "获取数据目录实例锁失败（{}）: {err}",
            lock_path.display()
        )),
    }
}

/// 创建目录并强制收紧为仅本机用户可访问（Unix `0o700`），保留原始 `io::ErrorKind`。
fn ensure_private_dir_io(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// 创建目录并强制收紧为仅本机用户可访问（Unix `0o700`），失败直接报错。
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    ensure_private_dir_io(dir).map_err(io_err)
}

/// 若文件存在则将其权限收紧为 `0o600`（用于 `mesh.db` / `-wal` / `-shm` / `noise.key` 等敏感落盘文件）。
pub(crate) fn tighten_private_file(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_err(err)),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 若数据库文件尚不存在，则以 `0o600` 预先创建空文件，消除首次打开 SQLite 时的宽松权限窗口。
pub(crate) fn precreate_private_file(path: &Path) -> Result<(), StoreError> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    if path.exists() {
        return tighten_private_file(path);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => tighten_private_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => tighten_private_file(path),
        Err(err) => Err(io_err(err)),
    }
}

/// 以仅本机用户可读写的权限原子落盘（保留 `io::ErrorKind`，供并发遇 `NotFound` 重试）。
pub(crate) fn write_private_atomic_io(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        ensure_private_dir_io(dir)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4().simple()));

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let write_res = options.open(&tmp).and_then(|mut file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// 以仅本机用户可读写的权限原子落盘（唯一临时文件 + 显式 `0o600` + `sync_all` + `rename` + 父目录 fsync）。
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    write_private_atomic_io(path, bytes).map_err(io_err)
}

pub(crate) fn io_err(err: impl std::fmt::Display) -> StoreError {
    StoreError::Query(format!("私有文件读写失败: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_lock_is_exclusive_and_reacquirable_after_drop() {
        let dir = std::env::temp_dir().join(format!("mesh-lock-test-{}", Uuid::new_v4()));
        let first = acquire_data_dir_lock(&dir).unwrap();
        let err = acquire_data_dir_lock(&dir)
            .err()
            .expect("重复加锁必须被拒绝");
        assert!(err.contains("占用"), "错误应提示占用: {err}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join(HUB_LOCK_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        drop(first);
        let second = acquire_data_dir_lock(&dir).unwrap();
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
