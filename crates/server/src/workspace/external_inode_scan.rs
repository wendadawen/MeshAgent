//! Electron `userData` 目录推导与 Hub/Electron 受保护目录的批量硬链接 inode 扫描（供 `external_files` 复用）。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{is_hub_internal_under, is_workspace_segment, lexical_normalize};

/// 硬链接敏感 inode 扫描单次遍历上限（超出后按 fail-closed 拦截，避免深层目录放大延迟或漏检）。
const MAX_SENSITIVE_INODE_SCAN: usize = 20_000;

/// 去重登记目录的规范路径（目录未创建时沿最近存在祖先规范化）与词法归一化路径。
pub(super) fn push_root_variants(roots: &mut Vec<PathBuf>, dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    let raw = lexical_normalize(dir);
    let canon = fs::canonicalize(dir).ok().or_else(|| {
        let mut cur = raw.as_path();
        let mut tail = Vec::new();
        while let Some(parent) = cur.parent() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            }
            if let Ok(mut base) = fs::canonicalize(parent) {
                for seg in tail.into_iter().rev() {
                    base.push(seg);
                }
                return Some(base);
            }
            if parent == cur {
                break;
            }
            cur = parent;
        }
        None
    });
    if let Some(c) = canon {
        let norm = lexical_normalize(&c);
        if !roots.iter().any(|existing| existing == &norm) {
            roots.push(norm);
        }
    }
    if !roots.iter().any(|existing| existing == &raw) {
        roots.push(raw);
    }
}

pub(super) fn collect_electron_user_data_roots(
    env_override: Option<&OsStr>,
    home: Option<&Path>,
    xdg_config_home: Option<&OsStr>,
    appdata: Option<&OsStr>,
    os: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(raw) = env_override
        && let Some(s) = raw.to_str()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            push_root_variants(&mut out, Path::new(trimmed));
        }
    }
    match os {
        "macos" => {
            if let Some(h) = home {
                push_root_variants(&mut out, &h.join("Library/Application Support/MeshAgent"));
            }
        }
        "windows" => {
            if let Some(raw) = appdata
                && !raw.is_empty()
            {
                push_root_variants(&mut out, &Path::new(raw).join("MeshAgent"));
            }
            if let Some(h) = home {
                push_root_variants(&mut out, &h.join("AppData/Roaming/MeshAgent"));
            }
        }
        _ => {
            if let Some(raw) = xdg_config_home
                && !raw.is_empty()
            {
                let xdg = Path::new(raw);
                if xdg.is_absolute() {
                    push_root_variants(&mut out, &xdg.join("MeshAgent"));
                }
            }
            if let Some(h) = home {
                push_root_variants(&mut out, &h.join(".config/MeshAgent"));
            }
        }
    }
    out
}

/// Chromium 纯缓存子目录（仅在硬链接 inode 扫描中跳过，避免海量缓存文件吃光预算触发全机误拦截；
/// `Crashpad` 与 `Service Worker` 可能含敏感凭据，不得跳过；路径规则 `PathPolicy::is_sensitive` 仍整体屏蔽 Electron `userData`）。
#[cfg(unix)]
fn is_electron_cache_dir(name: &OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    matches!(
        s.to_ascii_lowercase().as_str(),
        "cache"
            | "code cache"
            | "gpucache"
            | "shadercache"
            | "grshadercache"
            | "dawncache"
            | "dawngraphitecache"
            | "dawnwebgpucache"
            | "component_crx_cache"
    )
}

#[cfg(unix)]
pub(super) fn scan_sensitive_inodes(
    data_roots: &[PathBuf],
    electron_roots: &[PathBuf],
    targets: &[(u64, u64)],
) -> HashSet<(u64, u64)> {
    scan_sensitive_inodes_with_budget(
        data_roots,
        electron_roots,
        targets,
        MAX_SENSITIVE_INODE_SCAN,
    )
}

#[cfg(unix)]
pub(super) fn scan_sensitive_inodes_with_budget(
    data_roots: &[PathBuf],
    electron_roots: &[PathBuf],
    targets: &[(u64, u64)],
    per_group_budget: usize,
) -> HashSet<(u64, u64)> {
    if targets.is_empty() || (data_roots.is_empty() && electron_roots.is_empty()) {
        return HashSet::new();
    }
    let target_set: HashSet<(u64, u64)> = targets.iter().copied().collect();
    let mut matched = HashSet::new();
    let mut seen_dirs = HashSet::new();
    let mut hub_budget = per_group_budget;
    for root in data_roots {
        if !collect_under(
            root,
            true,
            &target_set,
            &mut matched,
            &mut seen_dirs,
            &mut hub_budget,
        ) {
            return target_set;
        }
        if matched.len() == target_set.len() {
            return matched;
        }
    }
    let mut electron_budget = per_group_budget;
    for root in electron_roots {
        if !collect_under(
            root,
            false,
            &target_set,
            &mut matched,
            &mut seen_dirs,
            &mut electron_budget,
        ) {
            return target_set;
        }
        if matched.len() == target_set.len() {
            return matched;
        }
    }
    matched
}

/// 扫描单个受保护根目录；返回 `false` 表示遇到读取错误或超出预算（调用方须 fail-closed）。
#[cfg(unix)]
fn collect_under(
    root: &Path,
    hub_only: bool,
    targets: &HashSet<(u64, u64)>,
    matched: &mut HashSet<(u64, u64)>,
    seen_dirs: &mut HashSet<(u64, u64)>,
    budget: &mut usize,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let root_meta = match fs::metadata(root) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if !seen_dirs.insert((root_meta.dev(), root_meta.ino())) {
        return true;
    }
    let mut stack: Vec<(PathBuf, bool)> = Vec::new();
    let root_entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    for entry in root_entries {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let Ok(entry) = entry else { return false };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            let id = (meta.dev(), meta.ino());
            if targets.contains(&id) && (!hub_only || is_hub_internal_under(&path, root)) {
                matched.insert(id);
                if matched.len() == targets.len() {
                    return true;
                }
            }
        } else if meta.is_dir() {
            // `sessions` 目录单独处理以跳过用户工作区 `sessions/<sid>/workspace`；
            // `browser-profile` 内同样跳过 Chromium 缓存目录，避免海量缓存吃光预算误触发 fail-closed。
            let name = entry.file_name();
            if hub_only && name.eq_ignore_ascii_case("sessions") {
                if !collect_session_entries(&path, targets, matched, &mut stack, budget) {
                    return false;
                }
                if matched.len() == targets.len() {
                    return true;
                }
            } else if !hub_only {
                if !is_electron_cache_dir(&name) {
                    stack.push((path, true));
                }
            } else {
                let in_chromium_profile = name.eq_ignore_ascii_case("browser-profile");
                stack.push((path, in_chromium_profile));
            }
        }
    }

    stack.reverse();
    while let Some((dir, skip_chromium_cache)) = stack.pop() {
        let Ok(dm) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if dm.file_type().is_symlink() || !dm.is_dir() || !seen_dirs.insert((dm.dev(), dm.ino())) {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        for entry in entries {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            let Ok(entry) = entry else { return false };
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && !meta.file_type().is_symlink()
            {
                if meta.is_file() {
                    let id = (meta.dev(), meta.ino());
                    if targets.contains(&id) && (!hub_only || is_hub_internal_under(&path, root)) {
                        matched.insert(id);
                        if matched.len() == targets.len() {
                            return true;
                        }
                    }
                } else if meta.is_dir()
                    && (!skip_chromium_cache || !is_electron_cache_dir(&entry.file_name()))
                {
                    stack.push((path, skip_chromium_cache));
                }
            }
        }
    }
    true
}

#[cfg(unix)]
fn collect_session_entries(
    sessions_dir: &Path,
    targets: &HashSet<(u64, u64)>,
    matched: &mut HashSet<(u64, u64)>,
    stack: &mut Vec<(PathBuf, bool)>,
    budget: &mut usize,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    match fs::symlink_metadata(sessions_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => return true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let sess_entries = match fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    for entry in sess_entries {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        let Ok(entry) = entry else { return false };
        let sess_path = entry.path();
        let Ok(sm) = fs::symlink_metadata(&sess_path) else {
            continue;
        };
        if sm.file_type().is_symlink() {
            continue;
        }
        if sm.is_file() {
            let id = (sm.dev(), sm.ino());
            if targets.contains(&id) {
                matched.insert(id);
                if matched.len() == targets.len() {
                    return true;
                }
            }
            continue;
        }
        if !sm.is_dir() {
            continue;
        }
        let children = match fs::read_dir(&sess_path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        for child in children {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            let Ok(child) = child else { return false };
            if is_workspace_segment(&child.file_name()) {
                continue;
            }
            let child_path = child.path();
            if let Ok(cm) = fs::symlink_metadata(&child_path)
                && !cm.file_type().is_symlink()
            {
                if cm.is_file() {
                    let id = (cm.dev(), cm.ino());
                    if targets.contains(&id) {
                        matched.insert(id);
                        if matched.len() == targets.len() {
                            return true;
                        }
                    }
                } else if cm.is_dir() {
                    stack.push((child_path, false));
                }
            }
        }
    }
    true
}
