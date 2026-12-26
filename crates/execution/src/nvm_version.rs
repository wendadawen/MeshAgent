//! `~/.nvm/versions/node/` 目录的严格 SemVer 2.0.0 版本解析与最新版本选择。

use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    Text(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        // SemVer 2.0.0：纯数字标识小于非数字标识；数字按数值比较，文本按字典序比较。
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct NvmVersion {
    core: [u32; 3],
    is_stable: bool,
    prerelease: Vec<PreIdent>,
}

impl Ord for NvmVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.core
            .cmp(&other.core)
            // SemVer 2.0.0：同主次修订号时，正式版高于所有预发布版本。
            .then_with(|| self.is_stable.cmp(&other.is_stable))
            .then_with(|| self.prerelease.cmp(&other.prerelease))
    }
}

impl PartialOrd for NvmVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn is_valid_semver_ident(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn parse_semver_num_no_leading_zero<T: std::str::FromStr>(part: &str) -> Option<T> {
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse::<T>().ok()
}

pub(super) fn parse_nvm_version(name: &str) -> Option<NvmVersion> {
    // SemVer 2.0.0：最多允许单个前导 `v`/`V`，拒绝多重 `vvv...`。
    let trimmed = name.strip_prefix(['v', 'V']).unwrap_or(name);
    let (without_build, build_meta) = match trimmed.split_once('+') {
        Some((base, build)) => (base, Some(build)),
        None => (trimmed, None),
    };
    if let Some(build) = build_meta
        && (build.is_empty() || !build.split('.').all(is_valid_semver_ident))
    {
        return None;
    }
    let (core_str, pre_str) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut core_parts = core_str.split('.');
    let core = [
        parse_semver_num_no_leading_zero(core_parts.next()?)?,
        parse_semver_num_no_leading_zero(core_parts.next()?)?,
        parse_semver_num_no_leading_zero(core_parts.next()?)?,
    ];
    if core_parts.next().is_some() {
        return None;
    }
    let (is_stable, prerelease) = match pre_str {
        None => (true, Vec::new()),
        Some("") => return None,
        Some(pre) => {
            let mut idents = Vec::new();
            for part in pre.split('.') {
                if !is_valid_semver_ident(part) {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    idents.push(PreIdent::Numeric(parse_semver_num_no_leading_zero(part)?));
                } else {
                    idents.push(PreIdent::Text(part.to_owned()));
                }
            }
            (false, idents)
        }
    };
    Some(NvmVersion {
        core,
        is_stable,
        prerelease,
    })
}

/// 在 `~/.nvm/versions/node/` 中选取版本号最新的 `bin` 目录，兼容 macOS 桌面端脱离 Shell 启动。
pub(super) fn latest_nvm_node_bin(home: &Path) -> Option<PathBuf> {
    let root = home.join(".nvm/versions/node");
    let entries = std::fs::read_dir(root).ok()?;
    let mut versions: Vec<(NvmVersion, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let bin = entry.path().join("bin");
            if !bin.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = parse_nvm_version(&name)?;
            Some((key, bin))
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().next().map(|(_, bin)| bin)
}
