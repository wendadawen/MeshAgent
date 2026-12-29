//! 本地凭证存储安全文件系统原语：`O_NOFOLLOW`、`nlink <= 1`、防软链父目录、跨实例文件锁、
//! 特殊权限位剥离、损坏文件隔离备份与保守 `.tmp` 回收。

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::traits::{ConnectorError, HubConfig};

/// 凭证文件大小上限（1 MiB），防止恶意或异常超大文件触发 OOM。
pub(super) const MAX_STORE_BYTES: u64 = 1024 * 1024;
/// 仅回收超过 1 小时的陈旧 `.tmp` 残留，避免误删他进程正在写入的活跃临时文件。
const STALE_TMP_AGE: Duration = Duration::from_secs(3600);

#[cfg(unix)]
const O_NOFOLLOW_FLAG: i32 = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6",
            target_arch = "sparc",
            target_arch = "sparc64",
            target_arch = "csky",
            target_arch = "hexagon",
            target_arch = "wasm32"
        )
    ))]
    {
        0o400_000
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0o100_000
    }
    // 注：rustc 无 alpha/parisc target_arch，未知 Unix 平台由下方 compile_error! 显式拦截，绝不回退为 0。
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
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x",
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
                target_arch = "csky",
                target_arch = "hexagon",
                target_arch = "wasm32"
            )
        )
    )))]
    {
        compile_error!("未配置当前 Unix 目标平台的 O_NOFOLLOW 常量，禁止静默回退为 0");
        0
    }
};

#[cfg(unix)]
const O_NONBLOCK_FLAG: i32 = {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0004
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6"
        )
    ))]
    {
        0o200
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        0o40_000
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x",
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k",
            target_arch = "csky",
            target_arch = "hexagon",
            target_arch = "wasm32"
        )
    ))]
    {
        0o4000
    }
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
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "s390x",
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
                target_arch = "csky",
                target_arch = "hexagon",
                target_arch = "wasm32"
            )
        )
    )))]
    {
        compile_error!("未配置当前 Unix 目标平台的 O_NONBLOCK 常量，禁止静默回退为 0");
        0
    }
};

/// 跨实例独占文件锁守卫：析构时显式释放 `unlock()`，避免句柄延迟回收延长锁占用。
pub(super) struct StoreLockGuard(File);

impl Drop for StoreLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn store_err(err: impl std::fmt::Display) -> ConnectorError {
    ConnectorError::Store(err.to_string())
}

#[cfg(unix)]
fn apply_no_follow(options: &mut OpenOptions, non_block: bool) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let flags = if non_block {
        O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG
    } else {
        O_NOFOLLOW_FLAG
    };
    options.custom_flags(flags);
}

#[cfg(unix)]
fn fsync_parent_dir(path: &Path) {
    if let Some(dir) = path.parent()
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all();
    }
}

/// 校验元数据必须为普通文件且在 Unix 上无多硬链接（`nlink <= 1`）。
pub(super) fn ensure_regular_single_link(meta: &std::fs::Metadata) -> Result<(), ConnectorError> {
    if meta.file_type().is_symlink() {
        return Err(store_err("Hub 列表文件不得为符号链接"));
    }
    if !meta.file_type().is_file() {
        return Err(store_err("Hub 列表路径必须是普通文件"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            return Err(store_err("Hub 列表文件不得存在多个硬链接"));
        }
    }
    Ok(())
}

/// 校验父目录不是符号链接；若 `create` 为 `true`，不存在时创建并收敛为 `0o700`。
pub(super) fn ensure_safe_parent_dir(path: &Path, create: bool) -> Result<(), ConnectorError> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(store_err("Hub 列表目录不得为符号链接"));
            }
            if !meta.file_type().is_dir() {
                return Err(store_err("Hub 列表父路径必须是目录"));
            }
            #[cfg(unix)]
            if create {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
                if (meta.mode() & 0o7777) != 0o700 {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(store_err)?;
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if create {
                std::fs::create_dir_all(dir).map_err(store_err)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(store_err)?;
                }
            }
            Ok(())
        }
        Err(err) => Err(store_err(err)),
    }
}

/// 以 `O_NOFOLLOW | O_NONBLOCK` 只读打开凭证文件，阻断末级符号链接跟随与 FIFO 阻塞。
pub(super) fn open_read_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    apply_no_follow(&mut options, true);
    options.open(path)
}

/// 在同目录获取跨实例/跨进程独占建议锁（`hubs-v4.json.lock`）。
pub(super) fn lock_store_exclusive(path: &Path) -> Result<StoreLockGuard, ConnectorError> {
    ensure_safe_parent_dir(path, true)?;
    let lock_path = path.with_extension("json.lock");
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        ensure_regular_single_link(&meta)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
        apply_no_follow(&mut options, true);
    }
    let file = options.open(&lock_path).map_err(store_err)?;
    let meta = file.metadata().map_err(store_err)?;
    ensure_regular_single_link(&meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if (meta.mode() & 0o7777) != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(store_err)?;
        }
    }
    file.lock().map_err(store_err)?;
    Ok(StoreLockGuard(file))
}

/// 仅在持有独占锁且确认目标仍是原文件 `(dev, ino)` 时隔离损坏凭证文件；
/// 仅在 `rename` 成功后收紧备份权限并 `fsync` 父目录。
pub(super) fn quarantine_corrupt_file(path: &Path, expected_meta: &std::fs::Metadata) {
    let Ok(cur) = std::fs::symlink_metadata(path) else {
        return;
    };
    if ensure_regular_single_link(&cur).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if cur.dev() != expected_meta.dev() || cur.ino() != expected_meta.ino() {
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = expected_meta;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_extension(format!(
        "json.corrupt.{secs}.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    if std::fs::rename(path, &backup).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o600));
            fsync_parent_dir(path);
        }
    }
}

/// 仅在非阻塞取得独占锁时清理其他 PID 且 mtime 超过 1 小时的陈旧 `.tmp` 残留，
/// 绝不误删任何存活进程正在写入的活跃临时文件。
pub(super) fn cleanup_stale_tmps(path: &Path) {
    let (Some(dir), Some(base_name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    if ensure_safe_parent_dir(path, false).is_err() {
        return;
    }
    let lock_path = path.with_extension("json.lock");
    let mut lock_opts = OpenOptions::new();
    lock_opts.read(true).write(true);
    #[cfg(unix)]
    apply_no_follow(&mut lock_opts, true);
    // 若锁文件存在且被他实例持有，立即放弃清理；锁文件不存在也不得在构造期贸然建锁文件。
    let _lock_guard = match lock_opts.open(&lock_path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Some(StoreLockGuard(file)),
            Err(_) => return,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let my_pid = std::process::id().to_string();
    let prefix = format!("{base_name}.");
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tmp") {
            continue;
        }
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let pid_part = rest.split('.').next().unwrap_or("");
        if pid_part == my_pid {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let is_old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= STALE_TMP_AGE);
        if is_old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 先写唯一 `0o600` 临时文件 + `sync_all` 再原子替换并 fsync 目录，避免异常掉电损坏本地凭证表。
pub(super) fn write_private(path: &Path, hubs: &[HubConfig]) -> Result<(), ConnectorError> {
    ensure_safe_parent_dir(path, true)?;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        ensure_regular_single_link(&meta)?;
    }
    let bytes = serde_json::to_vec_pretty(hubs).map_err(store_err)?;
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err(store_err("Hub 列表内容超出大小上限"));
    }
    let nonce = uuid::Uuid::new_v4().simple();
    let tmp = path.with_extension(format!("json.{}.{nonce}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
        apply_no_follow(&mut options, false);
    }
    let write_res = options.open(&tmp).and_then(|mut file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()
    });
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(store_err(err));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(store_err(err));
    }
    #[cfg(unix)]
    fsync_parent_dir(path);
    Ok(())
}
