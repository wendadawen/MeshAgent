//! 私有文件权限、防软链校验、原子落盘与数据目录单实例锁。
//!
//! 位于 crate 根目录，供 `storage`、`workspace`、`gateway`、`team` 与 `logging` 共享单一实现，
//! 严禁在业务模块重复手写 `0600` 原子写盘或目录权限收敛逻辑。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// 数据目录单实例独占锁文件名（禁止多个 Hub 实例并发读写同一数据库与会话状态）。
pub const HUB_LOCK_FILE: &str = "hub.lock";

#[cfg(unix)]
fn unix_open_flags(nonblock: bool) -> Option<i32> {
    let pair = if cfg!(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )) {
        Some((0x0100, 0x0004))
    } else if cfg!(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    )) {
        Some((0o100_000, 0o4000))
    } else if cfg!(any(target_os = "linux", target_os = "android")) {
        Some((0o400_000, 0o4000))
    } else {
        None
    };
    pair.map(|(nf, nb)| if nonblock { nf | nb } else { nf })
}

/// 在 Unix 上为 `OpenOptions` 附加 `O_NOFOLLOW`，从内核打开阶段阻断末级符号链接跟随。
pub(crate) fn apply_no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    if let Some(flags) = unix_open_flags(false) {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// 在 Unix 上同时附加 `O_NOFOLLOW | O_NONBLOCK`，防止常规文件被原子替换为 FIFO 后永久阻塞。
pub(crate) fn apply_no_follow_nonblock(options: &mut OpenOptions) {
    #[cfg(unix)]
    if let Some(flags) = unix_open_flags(true) {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = options;
}

/// 直接基于已打开文件句柄收紧权限至 `0o600`（Unix `fchmod`），避免按路径 `chmod` 的竞态窗口。
pub(crate) fn tighten_open_file(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// 校验两份元数据指向同一底层文件实体（Unix 比对 `(dev, ino)`，非 Unix 回退长度与时间戳）。
pub(crate) fn same_file_identity(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
            && a.modified().ok() == b.modified().ok()
            && a.created().ok() == b.created().ok()
    }
}

/// 拒绝 Unix 多硬链接文件（`nlink > 1`），防止经硬链接越权读取、篡改权限或污染宿主受害文件。
pub(crate) fn verify_single_hardlink(meta: &fs::Metadata, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("拒绝访问多硬链接文件: {}", path.display()),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, path);
    Ok(())
}

/// 校验目标路径若存在则必须为非软链且无多硬链接（`nlink <= 1`）的普通文件；存在返回 `Ok(true)`，不存在返回 `Ok(false)`。
pub(crate) fn verify_single_link_regular_or_missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            verify_single_hardlink(&meta, path)?;
            Ok(true)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径为符号链接或非普通文件: {}", path.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// 以只读且禁止跟随末级符号链接的方式打开单链接普通文件，并复核已打开句柄的普通文件类型、`nlink <= 1` 与 `(dev, ino)` 一致性。
pub fn open_regular_readonly(path: &Path) -> io::Result<File> {
    let before = fs::symlink_metadata(path)?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径为符号链接或非普通文件: {}", path.display()),
        ));
    }
    verify_single_hardlink(&before, path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    apply_no_follow_nonblock(&mut options);
    let file = options.open(path)?;
    let after = file.metadata()?;
    if !after.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径不是普通文件: {}", path.display()),
        ));
    }
    verify_single_hardlink(&after, path)?;
    if !same_file_identity(&before, &after) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("打开期间文件身份发生变化: {}", path.display()),
        ));
    }
    Ok(file)
}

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
    ensure_private_dir(data_dir).map_err(|err| format!("创建私有数据目录失败: {err}"))?;
    let lock_path = data_dir.join(HUB_LOCK_FILE);
    verify_single_link_regular_or_missing(&lock_path)
        .map_err(|err| format!("校验数据目录实例锁失败（{}）: {err}", lock_path.display()))?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    apply_no_follow(&mut options);
    let mut file = options
        .open(&lock_path)
        .map_err(|err| format!("打开数据目录实例锁失败（{}）: {err}", lock_path.display()))?;
    let meta = file.metadata().map_err(|err| {
        format!(
            "读取数据目录实例锁元数据失败（{}）: {err}",
            lock_path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "数据目录实例锁不是普通文件（{}）",
            lock_path.display()
        ));
    }
    verify_single_hardlink(&meta, &lock_path)
        .map_err(|err| format!("校验数据目录实例锁失败（{}）: {err}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = tighten_open_file(&file);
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

/// 判断已存在目录是否为系统顶层固定别名软链（如 macOS `/tmp -> /private/tmp`、`/var -> /private/var`）。
#[cfg(unix)]
fn is_os_root_symlink_alias(path: &Path) -> bool {
    matches!(path.to_str(), Some("/tmp" | "/var" | "/etc"))
}

#[cfg(not(unix))]
fn is_os_root_symlink_alias(_path: &Path) -> bool {
    false
}

/// 逐级校验缺失父目录链路无攻击软链，并以 `0o700` 创建每一级缺失目录（仅容忍系统顶层固定软链别名）。
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = dir.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !is_os_root_symlink_alias(&cursor) || !cursor.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("路径包含符号链接目录或非目录: {}", cursor.display()),
                    ));
                }
                break;
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("路径为非目录: {}", cursor.display()),
                ));
            }
            Ok(_) => {
                if missing.is_empty() {
                    return restrict_verified_dir_mode(&cursor);
                }
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name().map(std::ffi::OsStr::to_owned) else {
                    return Err(err);
                };
                missing.push(name);
                if !cursor.pop() || cursor.as_os_str().is_empty() {
                    break;
                }
            }
            Err(err) => return Err(err),
        }
    }
    for name in missing.into_iter().rev() {
        cursor.push(name);
        create_dir_atomic(&cursor, true)?;
    }
    Ok(())
}

/// 若普通文件存在则将其权限收紧为 `0o600`（拒绝跟随符号链接或修改多硬链接文件权限）。
pub fn tighten_private_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            verify_single_hardlink(&meta, path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("拒绝修改符号链接或非普通文件权限: {}", path.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// 若文件尚不存在，则以 `0o600` 预先创建空文件（确保父目录为私有真实目录），消除宽松权限窗口。
pub fn precreate_private_file(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        ensure_private_dir(dir)?;
    }
    if fs::symlink_metadata(path).is_ok() {
        return tighten_private_file(path);
    }
    match open_private_new(path) {
        Ok(file) => tighten_open_file(&file),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => tighten_private_file(path),
        Err(err) => Err(err),
    }
}

/// 以 `0600` 唯一临时文件写入并原子 `rename` 覆盖目标文件（绝不覆盖软链或非普通文件）。
pub fn write_private_atomic(target: &Path, payload: &[u8]) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "目标文件缺少父目录"))?;
    if !parent.as_os_str().is_empty() {
        let pmeta = fs::symlink_metadata(parent)?;
        let bad = if pmeta.file_type().is_symlink() {
            !is_os_root_symlink_alias(parent) || !parent.is_dir()
        } else {
            !pmeta.is_dir()
        };
        if bad {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("父目录为符号链接或非目录: {}", parent.display()),
            ));
        }
    }
    verify_regular_file_or_missing(target)?;
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let uid = Uuid::new_v4().simple();
    // 严格保证临时文件名 <= 255 字节，避免合法长文件名（218..=255B）触发 ENAMETOOLONG。
    let tmp_name = if stem.len() + 38 <= 255 {
        format!(".{stem}.{uid}.tmp")
    } else {
        format!(".t.{uid}.tmp")
    };
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut file = open_private_new(&tmp_path)?;
        tighten_open_file(&file)?;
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

/// 先确保父目录存在且为 `0o700` 真实目录，再以 `0600` 唯一临时文件原子落盘。
pub fn write_private_atomic_mkdir(target: &Path, payload: &[u8]) -> io::Result<()> {
    if let Some(dir) = target.parent()
        && !dir.as_os_str().is_empty()
    {
        ensure_private_dir(dir)?;
    }
    write_private_atomic(target, payload)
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

/// 校验目标路径若存在则必须为非软链的普通文件；存在返回 `Ok(true)`，不存在返回 `Ok(false)`。
pub fn verify_regular_file_or_missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("路径为符号链接或非普通文件: {}", path.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn sync_parent_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn create_dir_atomic(dir: &Path, private: bool) -> io::Result<()> {
    #[cfg(unix)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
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
            if private {
                restrict_verified_dir_mode(dir)?;
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn restrict_verified_dir_mode(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "拒绝修改符号链接或非目录权限",
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    // 只读目录（如 `0o555`）直接报 PermissionDenied，绝不在拿锁失败前篡改为 `0o500`。
    if mode & 0o200 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("私有目录缺少写入权限（{mode:o}）: {}", dir.display()),
        ));
    }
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
fn open_private_new(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    apply_no_follow(&mut options);
    options.open(path)
}

#[cfg(not(unix))]
fn open_private_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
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

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_targets_for_private_write_and_tighten() {
        let dir = std::env::temp_dir().join(format!("mesh-fsutil-sym-{}", Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"orig").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(write_private_atomic(&link, b"bad").is_err());
        assert!(tighten_private_file(&link).is_err());
        assert!(remove_verified_file(&link).is_err());
        assert!(open_regular_readonly(&link).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"orig");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_atomic_tightens_preexisting_loose_private_dir() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("mesh-fsutil-mode-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        create_dir_atomic(&dir, true).unwrap();
        let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_hardlink_targets_for_readonly_tighten_and_lock() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("mesh-fsutil-hl-{}", Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"keep-untouched").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();

        let link = dir.join("hardlink.txt");
        fs::hard_link(&victim, &link).unwrap();
        assert!(open_regular_readonly(&link).is_err());
        assert!(tighten_private_file(&link).is_err());

        let lock_dir = dir.join("data");
        ensure_private_dir(&lock_dir).unwrap();
        fs::hard_link(&victim, lock_dir.join(HUB_LOCK_FILE)).unwrap();
        assert!(acquire_data_dir_lock(&lock_dir).is_err());

        assert_eq!(fs::read(&victim).unwrap(), b"keep-untouched");
        let mode = fs::symlink_metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let _ = fs::remove_dir_all(&dir);
    }
}
