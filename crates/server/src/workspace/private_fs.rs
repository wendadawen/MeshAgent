//! 受保护私有文件原子读写原语：拒绝软链穿透、强制 `0700` 目录与 `0600` 原子替换落盘。
//!
//! 供 `bg_tasks`、`bg_mcp` 以及上层 `team` 令牌管理复用，避免各模块重复手写原子写逻辑。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 确保 `<data_dir>/runtime[/<sub>]` 每一级均为真实目录（绝不穿越软链），受保护目录强制 `0700`。
pub fn ensure_runtime_subdir(data_dir: &Path, sub: Option<&str>) -> io::Result<PathBuf> {
    ensure_real_dir(data_dir, false)?;
    let runtime = data_dir.join("runtime");
    ensure_real_dir(&runtime, true)?;
    match sub {
        Some(name) => {
            let child = runtime.join(name);
            ensure_real_dir(&child, true)?;
            Ok(child)
        }
        None => Ok(runtime),
    }
}

/// 仅对已核实非软链的真实目录建目录或收敛权限，新建私有目录时原子指定 `0700`。
pub fn ensure_real_dir(dir: &Path, private: bool) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
            if private {
                restrict_verified_dir_mode(dir)?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径为符号链接或非目录: {}", dir.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => create_dir_atomic(dir, private),
        Err(err) => Err(err),
    }
}

/// 以 `0600` 唯一临时文件写入并原子 `rename` 覆盖目标文件（目标若已存在则必须为普通文件，绝不覆盖软链）。
pub fn write_private_atomic(target: &Path, payload: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(target)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "写入目标为符号链接或非普通文件",
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "目标文件缺少父目录"))?;
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = open_private_new(&tmp_path)?;
        file.write_all(payload)?;
        file.flush()?;
        file.sync_all()?;
        // 仅允许原子 rename 替换；失败时绝不删除原文件重试，保住旧数据。
        fs::rename(&tmp_path, target)?;
        sync_parent_dir(parent);
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn sync_parent_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// 仅当目标为已核实的普通文件时删除；不存在视为成功，拒绝删除软链或目录。
pub fn remove_verified_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "拒绝删除符号链接或非普通文件",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn create_dir_atomic(dir: &Path, private: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    #[cfg(not(unix))]
    let _ = private;
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("路径为符号链接或非目录: {}", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn restrict_verified_dir_mode(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "拒绝修改符号链接或非目录权限",
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_verified_dir_mode(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn open_private_new(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}
