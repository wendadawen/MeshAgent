//! 各家 CLI 共用的版本行提取与语义版本比较。
use super::{strip_noise, truncate_chars};

/// 带预发布标记的语义版本号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Semver {
    major: u32,
    minor: u32,
    patch: u32,
    prerelease: bool,
}

impl Semver {
    fn at_least(self, min: (u32, u32, u32)) -> bool {
        (self.major, self.minor, self.patch, !self.prerelease) >= (min.0, min.1, min.2, true)
    }
}

/// 解析 `X.Y.Z` 语义版本号（跳过名称内无关数字如 `antigravity2 1.4.0`、`(v2) 1.5.30`、
/// 忽略 2 段报错数字如 `Error 4.04`，并兼容连字符前缀 `agy-1.5.30`）。
pub(crate) fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let v = parse_semver_internal(raw)?;
    Some((v.major, v.minor, v.patch))
}

/// 判断版本字符串是否达到指定最低稳定版本（预发布版严格小于同号正式版，如 `1.5.0-alpha.1 < 1.5.0`）。
pub(crate) fn version_at_least(raw: Option<&str>, min: (u32, u32, u32)) -> bool {
    raw.and_then(parse_semver_internal)
        .is_some_and(|v| v.at_least(min))
}

fn parse_semver_internal(raw: &str) -> Option<Semver> {
    let mut prev_is_error_cue = false;
    for token in raw.trim().split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '/')
    }) {
        if token.is_empty() {
            continue;
        }
        let low = token.to_ascii_lowercase();
        if let Some(parsed) = parse_version_token(token)
            && !prev_is_error_cue
        {
            return Some(parsed);
        }
        prev_is_error_cue = matches!(
            low.as_str(),
            "error" | "err" | "code" | "status" | "http" | "tls" | "port" | "pid" | "exit"
        );
    }
    None
}

fn parse_version_token(token: &str) -> Option<Semver> {
    let stripped = token
        .strip_prefix("agy_acp_server_")
        .or_else(|| token.strip_prefix('v'))
        .or_else(|| token.strip_prefix('V'))
        .unwrap_or(token);
    if let Some(v) = parse_core_semver(stripped) {
        return Some(v);
    }
    // 兼容 `agy-1.5.30`、`foo-bar-v1.5.30` 等连字符前缀，同时绝不把 `1.5.0-alpha.1` 的预发布后缀误拆为新版本。
    let mut rest = token;
    while let Some((_, tail)) = rest.split_once('-') {
        let cand = tail
            .strip_prefix('v')
            .or_else(|| tail.strip_prefix('V'))
            .unwrap_or(tail);
        if let Some(v) = parse_core_semver(cand) {
            return Some(v);
        }
        rest = tail;
    }
    None
}

fn parse_core_semver(candidate: &str) -> Option<Semver> {
    if !candidate.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    let (core, has_prerelease) = split_build_and_prerelease(candidate);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    // 严格要求完整 X.Y.Z 三段数字，防止 `Error 4.04` / `HTTP/1.1` / `TLS 1.3` 等两段数字误判。
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        major,
        minor,
        patch,
        prerelease: has_prerelease,
    })
}

fn split_build_and_prerelease(candidate: &str) -> (&str, bool) {
    let no_build = candidate
        .split_once('+')
        .map_or(candidate, |(head, _)| head);
    match no_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, true),
        Some((core, _)) => (core, false),
        None => (no_build, false),
    }
}

fn line_looks_like_version(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if low.starts_with("warning:")
        || low.starts_with("warn:")
        || low.starts_with("notice:")
        || low.starts_with("info:")
    {
        return false;
    }
    parse_semver(line).is_some()
}

pub(super) fn extract_version_line(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = strip_noise(raw);
    let picked = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && line_looks_like_version(line))
        .or_else(|| cleaned.lines().map(str::trim).find(|line| !line.is_empty()))?;
    let text = truncate_chars(picked, max_chars);
    if text.is_empty() { None } else { Some(text) }
}
