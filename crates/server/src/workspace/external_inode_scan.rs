//! Electron `userData` 目录推导与 Hub/Electron 受保护目录的批量硬链接 inode 扫描（供 `external_files` 复用）。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{is_hub_internal_under, lexical_normalize};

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

/// 按请求只收集真正有多个目录项的受保护文件。用户工作区不会进入遍历栈。
#[cfg(unix)]
pub(super) fn scan_sensitive_inodes(
    data_roots: &[PathBuf],
    electron_roots: &[PathBuf],
) -> io::Result<HashSet<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    let mut matched = HashSet::new();
    let mut visited = HashSet::new();
    for (root, hub) in data_roots
        .iter()
        .map(|r| (r, true))
        .chain(electron_roots.iter().map(|r| (r, false)))
    {
        let mut stack = vec![(root.clone(), !hub)];
        while let Some((dir, chrome)) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let m = fs::metadata(&dir)?;
            if !visited.insert((m.dev(), m.ino(), hub)) {
                continue;
            }
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_symlink() || (hub && !is_hub_internal_under(&path, root)) {
                    continue;
                }
                if kind.is_dir() {
                    let name = entry.file_name();
                    if !chrome || !is_electron_cache_dir(&name) {
                        stack.push((
                            path,
                            chrome
                                || (dir == *root && name.eq_ignore_ascii_case("browser-profile")),
                        ));
                    }
                } else if kind.is_file() {
                    let meta = match entry.metadata() {
                        Ok(m) => m,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e),
                    };
                    if meta.nlink() > 1 {
                        matched.insert((meta.dev(), meta.ino()));
                    }
                }
            }
        }
    }
    Ok(matched)
}
