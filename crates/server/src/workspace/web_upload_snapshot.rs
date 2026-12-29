//! 浏览器上传只读快照创建、过期回收与会话清理（严格不跟随符号链接）。

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::fs_util::{apply_no_follow_nonblock, ensure_real_dir};
use crate::workspace::external_files::{
    lexical_normalize, path_starts_with_safe, strip_verbatim_prefix,
};
use crate::workspace::traits::WorkspaceError;

/// 单个上传快照允许复制的最大体积上限（100 MiB），防止磁盘打满。
pub(super) const MAX_UPLOAD_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// 托管上传快照子目录名。
pub(super) const UPLOAD_SNAPSHOTS_DIR: &str = ".upload-snapshots";
/// 过期上传快照清理阈值（1 小时）。
const SNAPSHOT_STALE_TTL: Duration = Duration::from_secs(3600);
/// 单会话 `.upload-snapshots` 最大保留批次数（防短时间内重复上传撑满磁盘）。
const MAX_SNAPSHOT_BATCHES: usize = 32;
/// 单会话 `.upload-snapshots` 最大总字节上限（256 MiB）。
pub(super) const MAX_SNAPSHOT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// 弱引用锁表触发死项清理的条目数阈值。
const OWNER_LOCK_PRUNE_THRESHOLD: usize = 64;

fn acquire_owner_lock(owner_dir: &Path) -> Arc<Mutex<()>> {
    static OWNER_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let map_mutex = OWNER_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = fs::canonicalize(owner_dir).unwrap_or_else(|_| lexical_normalize(owner_dir));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > OWNER_LOCK_PRUNE_THRESHOLD {
        map.retain(|_, weak| weak.strong_count() > 0);
    }
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let created = Arc::new(Mutex::new(()));
    map.insert(key, Arc::downgrade(&created));
    created
}

struct SnapshotCleanupGuard(Option<PathBuf>);

impl Drop for SnapshotCleanupGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = remove_verified_snapshot_subdir(&dir);
        }
    }
}

fn remove_file_clearing_readonly(path: &Path) {
    #[cfg(not(unix))]
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
    let _ = fs::remove_file(path);
}

/// 迭代清理真实子目录（严禁跟随软链，兼容任意深度残留目录）；仅当目录实际不存在（`NotFound`）或成功删除时返回 `true`。
fn remove_verified_snapshot_subdir(dir: &Path) -> bool {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let mut stack = vec![(dir.to_path_buf(), false)];
    while let Some((cur, visited)) = stack.pop() {
        if visited {
            let _ = fs::remove_dir(&cur);
            continue;
        }
        let Ok(cm) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if cm.file_type().is_symlink() || !cm.is_dir() {
            continue;
        }
        stack.push((cur.clone(), true));
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Ok(em) = fs::symlink_metadata(&p)
                    && !em.file_type().is_symlink()
                {
                    if em.is_file() {
                        remove_file_clearing_readonly(&p);
                    } else if em.is_dir() {
                        stack.push((p, false));
                    }
                }
            }
        }
    }
    matches!(fs::symlink_metadata(dir), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
pub(super) fn remove_verified_snapshot_subdir_for_test(dir: &Path) -> bool {
    remove_verified_snapshot_subdir(dir)
}

fn batch_dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(cm) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if cm.file_type().is_symlink() || !cm.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p)
                    && !meta.file_type().is_symlink()
                {
                    if meta.is_file() {
                        total = total.saturating_add(meta.len());
                    } else if meta.is_dir() {
                        stack.push(p);
                    }
                }
            }
        }
    }
    total
}

fn prune_upload_snapshots_with_limits(
    snap_root: &Path,
    incoming_bytes: u64,
    max_batches: usize,
    max_total_bytes: u64,
    exempt_batch: Option<&Path>,
) {
    let Ok(entries) = fs::read_dir(snap_root) else {
        return;
    };
    let exempt_name = exempt_batch.and_then(Path::file_name);
    let now = SystemTime::now();
    let mut active: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if exempt_name.is_some() && p.file_name() == exempt_name {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let expired = now
            .duration_since(mtime)
            .is_ok_and(|age| age >= SNAPSHOT_STALE_TTL);
        if expired && remove_verified_snapshot_subdir(&p) {
            continue;
        }
        let bytes = batch_dir_bytes(&p);
        total_bytes = total_bytes.saturating_add(bytes);
        active.push((mtime, p, bytes));
    }
    // 按修改时间从旧到新排序；超批次数或总字节上限时淘汰最旧批次，豁免当前正在创建的 batch，
    // 且仅在实际删除成功后才扣减 remaining/total_bytes。
    active.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = active.len();
    for (_, path, bytes) in active {
        if remaining < max_batches && total_bytes.saturating_add(incoming_bytes) <= max_total_bytes
        {
            break;
        }
        if remove_verified_snapshot_subdir(&path) {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(bytes);
        }
    }
}

#[cfg(test)]
pub(super) fn prune_for_test(
    snap_root: &Path,
    incoming_bytes: u64,
    max_batches: usize,
    max_total_bytes: u64,
    exempt_batch: Option<&Path>,
) {
    prune_upload_snapshots_with_limits(
        snap_root,
        incoming_bytes,
        max_batches,
        max_total_bytes,
        exempt_batch,
    );
}

fn set_readonly_open_file(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o400))
    }
    #[cfg(not(unix))]
    {
        let mut perms = file.metadata()?.permissions();
        perms.set_readonly(true);
        file.set_permissions(perms)
    }
}

fn write_single_snapshot_file(
    owner_dir: &Path,
    slot_dir: &Path,
    mut src: File,
    src_meta: &Metadata,
    leaf_name: &OsString,
) -> Result<String, WorkspaceError> {
    ensure_real_dir(slot_dir, true)
        .map_err(|_| WorkspaceError::InvalidPath("安全限制：无法创建上传快照文件目录".into()))?;
    let dst_path = slot_dir.join(leaf_name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    apply_no_follow_nonblock(&mut options);
    let mut dst = options
        .open(&dst_path)
        .map_err(|err| WorkspaceError::Io(format!("创建上传快照失败: {err}")))?;
    let copied = io::copy(&mut src.by_ref().take(MAX_UPLOAD_FILE_BYTES + 1), &mut dst)
        .map_err(|err| WorkspaceError::Io(format!("写入上传快照失败: {err}")))?;
    if copied > MAX_UPLOAD_FILE_BYTES || copied != src_meta.len() {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：读取期间上传文件大小发生变化或超出上限".into(),
        ));
    }
    dst.sync_all()
        .map_err(|err| WorkspaceError::Io(format!("刷盘上传快照失败: {err}")))?;
    set_readonly_open_file(&dst)
        .map_err(|err| WorkspaceError::Io(format!("收紧上传快照只读权限失败: {err}")))?;
    drop(dst);

    let canon = fs::canonicalize(&dst_path)
        .map_err(|_| WorkspaceError::InvalidPath("安全限制：无法解析上传快照路径".into()))?;
    let canon_str = canon
        .to_str()
        .ok_or_else(|| WorkspaceError::InvalidPath("拒绝非 UTF-8 文件路径".into()))?;
    let clean = strip_verbatim_prefix(canon_str);
    if !path_starts_with_safe(&canon, owner_dir) {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：上传快照路径越界".into(),
        ));
    }
    Ok(clean)
}

/// 将单次请求的全部已校验文件写入同一 `<owner_dir>/.upload-snapshots/<uuid>/` 批次目录：
/// 先校验整批总字节 ≤ `max_total_bytes`，再在 `owner_dir` 互斥锁内淘汰旧批次（豁免当前批）并原子落盘。
pub(super) fn create_readonly_snapshot_batch_with_limits(
    owner_dir: &Path,
    files: Vec<(File, Metadata, OsString)>,
    max_batches: usize,
    max_total_bytes: u64,
) -> Result<Vec<String>, WorkspaceError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let total_incoming = files
        .iter()
        .try_fold(0u64, |acc, (_, meta, _)| acc.checked_add(meta.len()))
        .ok_or_else(|| WorkspaceError::InvalidPath("安全限制：上传文件总大小溢出上限".into()))?;
    if total_incoming > max_total_bytes {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：单批上传文件总大小超过 256 MiB 上限".into(),
        ));
    }

    let owner_lock = acquire_owner_lock(owner_dir);
    let _owner_guard = owner_lock.lock().unwrap_or_else(|e| e.into_inner());
    let snap_root = owner_dir.join(UPLOAD_SNAPSHOTS_DIR);
    ensure_real_dir(&snap_root, true)
        .map_err(|_| WorkspaceError::InvalidPath("安全限制：无法创建上传快照目录".into()))?;
    let batch_dir = snap_root.join(Uuid::new_v4().simple().to_string());
    ensure_real_dir(&batch_dir, true)
        .map_err(|_| WorkspaceError::InvalidPath("安全限制：无法创建上传快照子目录".into()))?;
    let mut guard = SnapshotCleanupGuard(Some(batch_dir.clone()));

    prune_upload_snapshots_with_limits(
        &snap_root,
        total_incoming,
        max_batches,
        max_total_bytes,
        Some(&batch_dir),
    );

    let mut out = Vec::with_capacity(files.len());
    for (idx, (src, src_meta, leaf_name)) in files.into_iter().enumerate() {
        let slot_dir = batch_dir.join(idx.to_string());
        out.push(write_single_snapshot_file(
            owner_dir, &slot_dir, src, &src_meta, &leaf_name,
        )?);
    }
    guard.0 = None;
    Ok(out)
}

pub(super) fn create_readonly_snapshot_batch(
    owner_dir: &Path,
    files: Vec<(File, Metadata, OsString)>,
) -> Result<Vec<String>, WorkspaceError> {
    create_readonly_snapshot_batch_with_limits(
        owner_dir,
        files,
        MAX_SNAPSHOT_BATCHES,
        MAX_SNAPSHOT_TOTAL_BYTES,
    )
}

/// 清理指定会话的托管上传快照目录（同步清理根部非软链普通文件并安全递归清理深层子目录，严禁跟随符号链接）。
pub(in crate::workspace) fn cleanup_owner_upload_snapshots_in(snap_root: &Path) {
    let owner_lock = snap_root.parent().map(acquire_owner_lock);
    let _owner_guard = owner_lock
        .as_ref()
        .map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
    let Ok(meta) = fs::symlink_metadata(snap_root) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(snap_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(em) = fs::symlink_metadata(&p)
                && !em.file_type().is_symlink()
            {
                if em.is_file() {
                    remove_file_clearing_readonly(&p);
                } else if em.is_dir() {
                    let _ = remove_verified_snapshot_subdir(&p);
                }
            }
        }
    }
    let _ = fs::remove_dir(snap_root);
}
