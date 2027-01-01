//! 有序目录分页。游标保存上一页末项的排序键，目录增删不改变已读位置。
use super::*;
#[derive(Eq, PartialEq)]
struct DirHeapItem(DirEntryInfo);

impl Ord for DirHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.name.cmp(&other.0.name)
    }
}

impl PartialOrd for DirHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Eq, PartialEq)]
struct FileHeapItem {
    entry: FileEntry,
    name_lower: String,
}

impl FileHeapItem {
    fn new(entry: FileEntry) -> Self {
        let name_lower = entry.name.to_lowercase();
        Self { entry, name_lower }
    }
}

impl Ord for FileHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .entry
            .is_dir
            .cmp(&self.entry.is_dir)
            .then_with(|| self.name_lower.cmp(&other.name_lower))
            .then_with(|| self.entry.name.cmp(&other.entry.name))
    }
}

impl PartialOrd for FileHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn push_bounded<T: Ord>(heap: &mut std::collections::BinaryHeap<T>, item: T, limit: usize) -> bool {
    if limit == 0 {
        return true;
    }
    if heap.len() < limit {
        heap.push(item);
        return false;
    }
    if let Some(top) = heap.peek()
        && item < *top
    {
        heap.pop();
        heap.push(item);
    }
    true
}

pub(super) fn list_dirs_sync(
    raw: &Path,
    policy: &PathPolicy,
    after: Option<&str>,
) -> Result<DirListing, WorkspaceError> {
    if policy.is_sensitive(raw) {
        return Err(WorkspaceError::FileAccessDenied(
            "受保护的敏感凭据路径".into(),
        ));
    }
    let current = std::fs::canonicalize(raw).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => WorkspaceError::NotFound(display_path(raw)),
        std::io::ErrorKind::PermissionDenied => {
            WorkspaceError::FileAccessDenied("系统无权访问该路径".into())
        }
        _ => WorkspaceError::Io(err.to_string()),
    })?;
    if policy.is_sensitive(&current) {
        return Err(WorkspaceError::FileAccessDenied(
            "受保护的敏感凭据路径".into(),
        ));
    }
    let meta = std::fs::metadata(&current).map_err(map_fs_io_err)?;
    if !meta.is_dir() {
        return Err(WorkspaceError::InvalidPath(format!(
            "路径不是目录: {}",
            display_path(&current)
        )));
    }
    if current.to_str().is_none() {
        return Err(WorkspaceError::InvalidPath("目录路径不是 UTF-8".into()));
    }
    let reader = std::fs::read_dir(&current).map_err(map_fs_io_err)?;
    let mut heap = std::collections::BinaryHeap::new();
    let mut truncated = false;
    for next in reader {
        let entry = next.map_err(map_fs_io_err)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || after.is_some_and(|last| name.as_str() <= last) {
            continue;
        }
        let child = entry.path();
        if policy.is_sensitive(&child) {
            continue;
        }
        let Ok(sym_meta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        let is_dir = if sym_meta.file_type().is_symlink() {
            let Ok(real) = std::fs::canonicalize(&child) else {
                continue;
            };
            if policy.is_sensitive(&real) {
                continue;
            }
            std::fs::metadata(&real).is_ok_and(|m| m.is_dir())
        } else {
            sym_meta.is_dir()
        };
        if !is_dir {
            continue;
        }
        let info = DirEntryInfo {
            name,
            path: display_path(&child),
        };
        if push_bounded(&mut heap, DirHeapItem(info), MAX_LIST_ENTRIES) {
            truncated = true;
        }
    }
    let entries: Vec<_> = heap.into_sorted_vec().into_iter().map(|i| i.0).collect();
    Ok(DirListing {
        next: entries.last().filter(|_| truncated).map(|e| e.name.clone()),
        current: display_path(&current),
        parent: current.parent().map(display_path),
        entries,
    })
}

pub(super) fn list_files_sync(
    target: &Path,
    rel_base: &str,
    visited_ancestors: &[PathBuf],
    policy: &PathPolicy,
    limit: usize,
    after: Option<&str>,
) -> Result<(Vec<FileEntry>, Option<String>), WorkspaceError> {
    let meta = std::fs::metadata(target).map_err(map_fs_io_err)?;
    if !meta.is_dir() {
        return Err(WorkspaceError::InvalidPath("目标不是目录".into()));
    }
    let reader = std::fs::read_dir(target).map_err(map_fs_io_err)?;
    let mut heap = std::collections::BinaryHeap::new();
    let cursor = after
        .and_then(|s| s.split_once(':'))
        .map(|(kind, name)| (kind == "d", name));
    let mut hardlinks: Vec<(FileEntry, (u64, u64))> = Vec::new();
    let mut truncated = false;
    for next in reader {
        let entry = next.map_err(map_fs_io_err)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == ".git" {
            continue;
        }
        let child = entry.path();
        if policy.is_sensitive(&child) {
            continue;
        }
        let Ok(sym_meta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        let child_meta = if sym_meta.file_type().is_symlink() {
            let Ok(real) = std::fs::canonicalize(&child) else {
                continue;
            };
            if policy.is_sensitive(&real) {
                continue;
            }
            let Ok(m) = std::fs::metadata(&real) else {
                continue;
            };
            if m.is_dir() && visited_ancestors.iter().any(|anc| anc.starts_with(&real)) {
                continue;
            }
            m
        } else {
            sym_meta
        };
        let hl_inode = multi_hardlink_inode(&child_meta);
        let logical = Path::new(rel_base).join(&name);
        let Some(rel) = to_slash_path(&logical) else {
            continue;
        };
        let is_dir = child_meta.is_dir();
        if let Some((was_dir, last)) = cursor.as_ref()
            && (!is_dir, name.to_lowercase(), name.as_str())
                <= (!*was_dir, last.to_lowercase(), *last)
        {
            continue;
        }
        let item = FileEntry {
            name,
            path: rel,
            is_dir,
            size: if is_dir { 0 } else { child_meta.len() },
            git_status: None,
            git_ignored: false,
            git_staged: false,
            git_path: None,
        };
        if let Some(inode) = hl_inode {
            hardlinks.push((item, inode));
        } else if push_bounded(&mut heap, FileHeapItem::new(item), limit) {
            truncated = true;
        }
    }
    if !hardlinks.is_empty() {
        #[cfg(unix)]
        let blocked_inodes =
            policy.find_sensitive_inodes(&hardlinks.iter().map(|(_, id)| *id).collect::<Vec<_>>());
        #[cfg(not(unix))]
        let blocked_inodes = std::collections::HashSet::<(u64, u64)>::new();
        for (entry, inode) in hardlinks {
            if !blocked_inodes.contains(&inode)
                && push_bounded(&mut heap, FileHeapItem::new(entry), limit)
            {
                truncated = true;
            }
        }
    }
    let entries: Vec<_> = heap
        .into_sorted_vec()
        .into_iter()
        .map(|i| i.entry)
        .collect();
    let next = entries
        .last()
        .filter(|_| truncated)
        .map(|e| format!("{}:{}", if e.is_dir { "d" } else { "f" }, e.name));
    Ok((entries, next))
}
