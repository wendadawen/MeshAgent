//! 私有文件权限、防软链校验、原子落盘与数据目录单实例锁。
//!
//! 位于 crate 根目录，供 `storage`、`workspace`、`gateway`、`team` 与 `logging` 共享单一实现，
//! 严禁在业务模块重复手写 `0600` 原子写盘或目录权限收敛逻辑。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// 数据目录单实例独占锁文件名（与桌面端同机启动器共享协议单一真源）。
pub use mesh_protocol::HUB_LOCK_FILE;

#[cfg(unix)]
fn unix_open_flags(nonblock: bool) -> Option<i32> {
    open_flags_for(std::env::consts::OS, std::env::consts::ARCH, nonblock)
}

#[cfg(any(unix, test))]
fn open_flags_for(os: &str, arch: &str, nonblock: bool) -> Option<i32> {
    // 核对自 `libc-0.2.191`，未知架构返回 `None` 避免误设错误标志位（如 MIPS 的 `0o4000` 是 `O_NOCTTY`）。
    let (nf, nb) = match (os, arch) {
        ("macos" | "ios" | "freebsd" | "netbsd" | "openbsd" | "dragonfly", _) => (0x0100, 0x0004),
        ("linux" | "android", "arm" | "aarch64" | "powerpc" | "powerpc64" | "m68k") => {
            (0o100_000, 0o4000)
        }
        ("linux" | "android", "mips" | "mips32r6" | "mips64" | "mips64r6") => (0o400_000, 0o200),
        ("linux" | "android", "sparc" | "sparc64") => (0o400_000, 0o40_000),
        (
            "linux" | "android",
            "x86" | "x86_64" | "riscv32" | "riscv64" | "loongarch64" | "s390x" | "csky",
        ) => (0o400_000, 0o4000),
        _ => return None,
    };
    Some(if nonblock { nf | nb } else { nf })
}

#[cfg(unix)]
fn apply_open_flags(options: &mut OpenOptions, nonblock: bool) {
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "mips",
                target_arch = "mips32r6",
                target_arch = "mips64",
                target_arch = "mips64r6",
                target_arch = "sparc",
                target_arch = "sparc64",
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x",
                target_arch = "csky",
            )
        )
    )))]
    compile_error!("未列举的 Unix 平台：拒绝静默省略 O_NOFOLLOW / O_NONBLOCK");
    if let Some(flags) = unix_open_flags(nonblock) {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(flags);
    }
}

/// 在 Unix 上为 `OpenOptions` 附加 `O_NOFOLLOW`，从内核打开阶段阻断末级符号链接跟随。
pub(crate) fn apply_no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    apply_open_flags(options, false);
    #[cfg(not(unix))]
    let _ = options;
}

/// 在 Unix 上同时附加 `O_NOFOLLOW | O_NONBLOCK`，防止常规文件被原子替换为 FIFO 后永久阻塞。
pub(crate) fn apply_no_follow_nonblock(options: &mut OpenOptions) {
    #[cfg(unix)]
    apply_open_flags(options, true);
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
    if std::os::unix::fs::MetadataExt::nlink(meta) > 1 {
        return Err(invalid_data("拒绝访问多硬链接文件", path));
    }
    #[cfg(not(unix))]
    let _ = (meta, path);
    Ok(())
}

fn verify_single_link_regular_meta(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            verify_single_hardlink(&meta, path)?;
            Ok(Some(meta))
        }
        Ok(_) => Err(invalid_data("路径为符号链接或非普通文件", path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// 校验目标路径若存在则必须为非软链且无多硬链接（`nlink <= 1`）的普通文件；存在返回 `Ok(true)`。
pub(crate) fn verify_single_link_regular_or_missing(path: &Path) -> io::Result<bool> {
    verify_single_link_regular_meta(path).map(|meta| meta.is_some())
}

/// 以只读且禁止跟随末级符号链接的方式打开单链接普通文件，并复核已打开句柄的普通文件类型、`nlink <= 1` 与 `(dev, ino)` 一致性。
pub fn open_regular_readonly(path: &Path) -> io::Result<File> {
    let before = fs::symlink_metadata(path)?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(invalid_data("路径为符号链接或非普通文件", path));
    }
    verify_single_hardlink(&before, path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    apply_no_follow_nonblock(&mut options);
    let file = options.open(path)?;
    let after = file.metadata()?;
    if !after.is_file() {
        return Err(invalid_data("路径不是普通文件", path));
    }
    verify_single_hardlink(&after, path)?;
    if !same_file_identity(&before, &after) {
        return Err(invalid_data("打开期间文件身份发生变化", path));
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
    let disp = lock_path.display();
    let lock_err = |msg: &str, err: io::Error| format!("{msg}（{disp}）: {err}");
    let before = verify_single_link_regular_meta(&lock_path)
        .map_err(|e| lock_err("校验数据目录实例锁失败", e))?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    apply_no_follow_nonblock(&mut options);
    let mut file = options
        .open(&lock_path)
        .map_err(|e| lock_err("打开数据目录实例锁失败", e))?;
    let meta = file
        .metadata()
        .map_err(|e| lock_err("读取数据目录实例锁元数据失败", e))?;
    if !meta.is_file() {
        return Err(format!("数据目录实例锁不是普通文件（{disp}）"));
    }
    verify_single_hardlink(&meta, &lock_path).map_err(|e| lock_err("校验数据目录实例锁失败", e))?;
    if let Some(ref before_meta) = before
        && !same_file_identity(before_meta, &meta)
    {
        return Err(format!("打开期间数据目录实例锁身份发生变化（{disp}）"));
    }
    match file.try_lock() {
        Ok(()) => {
            tighten_open_file(&file).map_err(|e| lock_err("收紧数据目录实例锁权限失败", e))?;
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
            Ok(DataDirLock { file })
        }
        Err(TryLockError::WouldBlock) => Err(format!(
            "数据目录已被另一个 Hub 实例占用（{disp}），请勿在同一目录重复启动"
        )),
        Err(TryLockError::Error(e)) => Err(lock_err("获取数据目录实例锁失败", e)),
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
        Ok(_) => Err(invalid_data("路径为符号链接或非目录", dir)),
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

fn is_real_or_os_alias_dir(path: &Path, meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        is_os_root_symlink_alias(path) && path.is_dir()
    } else {
        meta.is_dir()
    }
}

fn invalid_data(label: &str, path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{label}: {}", path.display()),
    )
}

fn reject_parent_dir(path: &Path) -> io::Result<()> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid_data("路径不得包含父目录跳转(..)", path));
    }
    Ok(())
}

fn verify_existing_ancestors(start: &Path) -> io::Result<()> {
    let mut anc = Some(start);
    while let Some(p) = anc {
        if p.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(p) {
            Ok(meta) if !is_real_or_os_alias_dir(p, &meta) => {
                return Err(invalid_data("祖先路径包含符号链接目录或非目录", p));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        anc = p.parent();
    }
    Ok(())
}

/// 校验路径不含 `..` 且全部已存在祖先无攻击软链或非目录，并以 `0o700` 创建缺失目录。
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    reject_parent_dir(dir)?;
    let mut missing = Vec::new();
    let mut cursor = dir.to_path_buf();
    let mut existing = None;
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if !is_real_or_os_alias_dir(&cursor, &meta) => {
                return Err(invalid_data("路径包含符号链接目录或非目录", &cursor));
            }
            Ok(meta) if meta.file_type().is_symlink() => break,
            Ok(_) => {
                existing = Some(cursor.clone());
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
    if let Some(ref base) = existing {
        verify_existing_ancestors(base)?;
        if missing.is_empty() {
            return restrict_verified_dir_mode(base);
        }
    }
    for name in missing.into_iter().rev() {
        cursor.push(name);
        create_dir_atomic(&cursor, true)?;
    }
    Ok(())
}

/// 若普通文件存在则打开句柄后以 `fchmod` 收紧为 `0o600`（拒绝软链、多硬链接与路径竞态）。
pub fn tighten_private_file(path: &Path) -> io::Result<()> {
    match open_regular_readonly(path) {
        Ok(file) => tighten_open_file(&file),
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
    write_private_atomic_cancellable(target, payload, &|| false)
}

/// 在临时文件写入与 `sync_all` 完成、执行 `fs::rename` 前一刻复核 `cancel`；若已取消则删临时文件并跳过覆盖。
fn write_private_atomic_cancellable(
    target: &Path,
    payload: &[u8],
    cancel: &dyn Fn() -> bool,
) -> io::Result<()> {
    if cancel() {
        return Ok(());
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "目标文件缺少父目录"))?;
    if !parent.as_os_str().is_empty()
        && !is_real_or_os_alias_dir(parent, &fs::symlink_metadata(parent)?)
    {
        return Err(invalid_data("父目录为符号链接或非目录", parent));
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
        // 在真正原子 rename 前一刻复核取消标志，防止写盘/sync 卡顿苏醒后覆盖新实例文件。
        if cancel() {
            let _ = fs::remove_file(&tmp_path);
            return Ok(());
        }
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
    write_private_atomic_mkdir_cancellable(target, payload, &|| false)
}

/// 支持取消复核的私有原子写盘：目录创建前与 `fs::rename` 前一刻均检查 `cancel`。
pub fn write_private_atomic_mkdir_cancellable(
    target: &Path,
    payload: &[u8],
    cancel: &dyn Fn() -> bool,
) -> io::Result<()> {
    if cancel() {
        return Ok(());
    }
    if let Some(dir) = target.parent()
        && !dir.as_os_str().is_empty()
    {
        ensure_private_dir(dir)?;
    }
    write_private_atomic_cancellable(target, payload, cancel)
}

/// 仅当目标为已核实的普通文件时删除；不存在视为成功，拒绝删除软链或目录。
pub fn remove_verified_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => fs::remove_file(path),
        Ok(_) => Err(invalid_data("拒绝删除符号链接或非普通文件", path)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// 逐级校验目标路径（不含 `..`、无祖先软链）若存在则必须为非软链的普通文件。
pub fn verify_regular_file_or_missing(path: &Path) -> io::Result<bool> {
    reject_parent_dir(path)?;
    if let Some(parent) = path.parent() {
        verify_existing_ancestors(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => Ok(true),
        Ok(_) => Err(invalid_data("路径为符号链接或非普通文件", path)),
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
                return Err(invalid_data("路径为符号链接或非目录", dir));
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
        return Err(invalid_data("拒绝修改符号链接或非目录权限", dir));
    }
    let mode = meta.permissions().mode() & 0o777;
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
#[path = "fs_util_tests.rs"]
mod tests;

#[cfg(test)]
mod cancel_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn write_private_atomic_mkdir_cancellable_skips_rename_and_removes_tmp() {
        let dir = std::env::temp_dir().join(format!("mesh-fsutil-cancel-{}", Uuid::new_v4()));
        ensure_private_dir(&dir).unwrap();
        let target = dir.join("target.json");
        fs::write(&target, b"old-content").unwrap();

        // 1. 入口即已取消：保留原文件且不产生临时文件。
        write_private_atomic_mkdir_cancellable(&target, b"new-a", &|| true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"old-content");
        // 2. 写盘与 sync_all 后、`fs::rename` 前一刻取消：删除临时文件且不覆盖目标。
        let checks = AtomicUsize::new(0);
        let cancel = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
        write_private_atomic_mkdir_cancellable(&target, b"new-b", &cancel).unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 3);
        assert_eq!(fs::read(&target).unwrap(), b"old-content");
        let names = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name());
        assert_eq!(names.count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
