//! 更新引擎公共基础工具：SemVer 2.0.0 单一真源解析比较与原子 JSON 落盘。

use std::cmp::Ordering;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use semver::Version;
use serde::Serialize;

/// 剥离首尾空白及可选单层 `v`/`V` 前缀。
pub(crate) fn strip_v_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

/// 按 SemVer 2.0.0 规范严格解析版本号（自动剥离可选前缀 `v` / `V`，拒绝前导零、正号与空构建号）。
pub(crate) fn parse_semver(raw: &str) -> Result<Version, String> {
    let clean = strip_v_prefix(raw);
    Version::parse(clean).map_err(|err| format!("无效版本号 `{raw}`: {err}"))
}

/// 按 SemVer 2.0.0 优先级规则比较版本号（忽略 `+build` 元数据）。
pub(crate) fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    let va = parse_semver(a).ok()?;
    let vb = parse_semver(b).ok()?;
    Some(va.cmp_precedence(&vb))
}

/// 判断远端版本是否严格高于当前版本。
#[cfg(any(feature = "android", test))]
pub(crate) fn is_newer_version(current: &str, remote: &str) -> Result<bool, String> {
    let cur = parse_semver(current)?;
    let rem = parse_semver(remote)?;
    Ok(rem.cmp_precedence(&cur).is_gt())
}

/// 原子写盘 JSON 文件（先写同目录进程唯一临时文件再 `rename` 替换，失败自动清理临时文件）。
pub(crate) async fn save_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<(), String> {
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("创建{label}目录失败: {err}"))?;
    }
    let body =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化{label}失败: {err}"))?;
    let seq = SAVE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("updater.json");
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = tokio::fs::write(&tmp, body).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("写入临时{label}失败: {err}"));
    }
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("保存{label}失败: {err}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_semver_2_edge_cases() {
        for bad in [
            "",
            "   ",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.0.0-01",
            "+1.2.3",
            "1.+2.3",
            "1.0.0+",
            "1.0.0-bad_char",
            "vv1.0.0",
        ] {
            assert!(parse_semver(bad).is_err(), "必须拒绝非法 SemVer: {bad:?}");
            assert_eq!(compare_semver(bad, "1.0.0"), None);
        }
    }

    #[test]
    fn compares_prerelease_and_ignores_build_metadata() {
        assert_eq!(
            compare_semver("0.8.0-beta.1", "0.8.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_semver("0.8.0", "0.8.0-rc.1"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_semver("0.8.0+build.1", "0.8.0+build.9"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_semver("0.8.0-alpha.2", "0.8.0-alpha.10"),
            Some(Ordering::Less)
        );
        assert_eq!(compare_semver("v1.0.0", "1.0.0"), Some(Ordering::Equal));
        assert!(is_newer_version("0.3.14-beta.1", "0.3.14").unwrap());
        assert!(!is_newer_version("1.2.3+build.1", "1.2.3+build.2").unwrap());
    }
}
