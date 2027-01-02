//! 更新引擎公共基础工具：SemVer 2.0.0 单一真源解析比较、进度计算与原子持久化 JSON 落盘。

use std::cmp::Ordering;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime};

use semver::Version;
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// SemVer 字符串最大字节上限（兼容预发布与构建号，防止超长 `+build` 触发 `ENAMETOOLONG`）。
const MAX_SEMVER_LEN: usize = 128;

/// 剥离首尾空白及可选单层 `v`/`V` 前缀。
/// 将单个 ASCII 十六进制字符转换为数值（大小写均可），非法字符返回 `None`。
pub(crate) fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn strip_v_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

/// 按 SemVer 2.0.0 规范严格解析版本号（自动剥离可选前缀 `v` / `V`，限制长度并拒绝前导零、正号与空构建号）。
pub(crate) fn parse_semver(raw: &str) -> Result<Version, String> {
    let clean = strip_v_prefix(raw);
    if clean.len() > MAX_SEMVER_LEN {
        return Err(format!("版本号过长（超出 {MAX_SEMVER_LEN} 字节上限）"));
    }
    Version::parse(clean).map_err(|err| format!("无效版本号 `{raw}`: {err}"))
}

/// 按 SemVer 2.0.0 优先级规则比较版本号（忽略 `+build` 元数据）。
pub(crate) fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    let va = parse_semver(a).ok()?;
    let vb = parse_semver(b).ok()?;
    Some(va.cmp_precedence(&vb))
}

/// 判断两个版本号按 SemVer 2.0.0 优先级是否相等（桌面端与移动端共用，忽略 `v` 前缀与 `+build` 元数据）。
pub fn is_same_version(a: &str, b: &str) -> bool {
    compare_semver(a, b).is_some_and(Ordering::is_eq)
}

/// 跨进程临时文件最小存活宽限期：仅清理修改时间早于该阈值的陈旧残片，防止误删活跃对端在途写入。
pub(crate) const STALE_TMP_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// 安全打开常规单链接文件的错误分类（防 symlink / hardlink / FIFO / TOCTOU）。
#[derive(Debug)]
pub(crate) enum RegularFileError {
    NotFound,
    Unsafe(String),
    Io(String),
}

/// 以防软链、防硬链且校验 `lstat`/`fstat` 一致性的方式打开常规文件，返回文件句柄与元数据。
pub(crate) async fn open_regular_single_link(
    path: &Path,
) -> Result<(tokio::fs::File, std::fs::Metadata), RegularFileError> {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(RegularFileError::NotFound),
        Err(err) => return Err(RegularFileError::Io(err.to_string())),
    };
    if !meta.is_file() {
        return Err(RegularFileError::Unsafe(
            "目标路径不是常规文件（已拒绝软链或特殊文件）".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            return Err(RegularFileError::Unsafe(
                "目标文件存在多个硬链接，已拒绝访问".into(),
            ));
        }
    }
    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(RegularFileError::NotFound),
        Err(err) => return Err(RegularFileError::Io(err.to_string())),
    };
    let fd_meta = file
        .metadata()
        .await
        .map_err(|err| RegularFileError::Io(err.to_string()))?;
    if !fd_meta.is_file() {
        return Err(RegularFileError::Unsafe(
            "打开的句柄不是常规文件，已拒绝访问".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fd_meta.nlink() > 1 || fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
            return Err(RegularFileError::Unsafe(
                "打开期间目标文件发生替换或存在硬链接，已拒绝访问".into(),
            ));
        }
    }
    Ok((file, fd_meta))
}

/// 安全读取有界常规单链接文件（防 symlink / hardlink / FIFO / 超大文件 / TOCTOU）。
pub(crate) async fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, RegularFileError> {
    let (file, meta) = open_regular_single_link(path).await?;
    if meta.len() > max_bytes {
        return Err(RegularFileError::Unsafe(format!(
            "文件超出安全大小上限（{max_bytes} 字节）"
        )));
    }
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .await
        .map_err(|err| RegularFileError::Io(err.to_string()))?;
    if buf.len() as u64 > max_bytes {
        return Err(RegularFileError::Unsafe(format!(
            "文件超出安全大小上限（{max_bytes} 字节）"
        )));
    }
    Ok(buf)
}

/// 判断给定 `Metadata` 的修改时间是否已超过 `max_age`。
pub(crate) fn is_metadata_stale(
    meta: &std::fs::Metadata,
    now: SystemTime,
    max_age: Duration,
) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age >= max_age)
}

/// 计算下载进度百分比（`0..=100`）；未知总大小（`total == 0`）时返回 `None`，全程使用 `u128` 避免大数值溢出截断。
pub fn download_progress_pct(downloaded: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    if downloaded >= total {
        return Some(100);
    }
    let pct = (u128::from(downloaded) * 100) / u128::from(total);
    Some(u64::try_from(pct).unwrap_or(100).min(100))
}

/// 判断远端版本是否严格高于当前版本。
#[cfg(any(feature = "http", test))]
pub fn is_newer_version(current: &str, remote: &str) -> Result<bool, String> {
    let cur = parse_semver(current)?;
    let rem = parse_semver(remote)?;
    Ok(rem.cmp_precedence(&cur).is_gt())
}

/// 清理崩溃进程（含已复用 PID）遗留的陈旧 `.{name}.{pid}.{seq}.tmp` 残留；仅保留宽限期内的在途写入，防止并发互删。
pub(crate) async fn cleanup_stale_tmps(path: &Path) {
    let (Some(parent), Some(base_name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    let prefix = format!(".{base_name}.");
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".tmp"))
        else {
            continue;
        };
        let Some((pid_part, seq_part)) = rest.split_once('.') else {
            continue;
        };
        let looks_owned_pattern = !pid_part.is_empty()
            && pid_part.bytes().all(|b| b.is_ascii_digit())
            && !seq_part.is_empty()
            && seq_part.bytes().all(|b| b.is_ascii_digit());
        if !looks_owned_pattern {
            continue;
        }
        let is_stale = entry
            .metadata()
            .await
            .ok()
            .is_some_and(|m| is_metadata_stale(&m, now, STALE_TMP_MAX_AGE));
        if is_stale {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// 在 Unix 上将目标文件所在父目录刷盘，确保原子重命名后的目录项持久落盘。
pub(crate) async fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir = parent.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        })
        .await;
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 原子写盘 JSON 文件（`0o600` 权限 + `create_new` 撞名递增重试 + `sync_all` + `rename` + 父目录 `sync_all`）。
pub(crate) async fn save_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<(), String> {
    const MAX_CREATE_RETRIES: usize = 64;
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("创建{label}目录失败: {err}"))?;
    }
    cleanup_stale_tmps(path).await;
    let body =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化{label}失败: {err}"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("updater.json");
    let pid = std::process::id();
    let mut created = None;
    for _ in 0..MAX_CREATE_RETRIES {
        let seq = SAVE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let tmp = path.with_file_name(format!(".{name}.{pid}.{seq}.tmp"));
        let mut open_opts = tokio::fs::OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        open_opts.mode(0o600);
        match open_opts.open(&tmp).await {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("写入临时{label}失败: {err}")),
        }
    }
    let Some((tmp, mut file)) = created else {
        return Err(format!("写入临时{label}失败: 临时文件名连续冲突"));
    };
    let write_res = async {
        file.write_all(body.as_bytes()).await?;
        file.sync_all().await
    }
    .await;
    drop(file);
    if let Err(err) = write_res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("写入临时{label}失败: {err}"));
    }
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("保存{label}失败: {err}"));
    }
    sync_parent_dir(path).await;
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
        assert!(is_same_version("v1.0.0+1", "1.0.0+2"));
        assert!(!is_same_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("0.3.14-beta.1", "0.3.14").unwrap());
        assert!(!is_newer_version("0.3.14", "0.3.14-rc.1").unwrap());
        assert!(is_newer_version("v0.3.13", "v0.3.14").unwrap());
        assert!(!is_newer_version("0.3.14", "0.3.14").unwrap());
        assert!(!is_newer_version("1.2.3+build.1", "1.2.3+build.2").unwrap());
        assert!(!is_newer_version("1.2.3-rc.1+abc", "1.2.3-rc.1+def").unwrap());
        assert!(is_newer_version("1.2.3-rc.1+build.9", "1.2.3+build.1").unwrap());
        let long_ver = format!("1.0.0+{}", "a".repeat(MAX_SEMVER_LEN));
        assert!(parse_semver(&long_ver).is_err());
        assert!(!is_same_version(&long_ver, "1.0.0"));
        assert!(is_newer_version("0.9.0", &long_ver).is_err());
        assert_eq!(download_progress_pct(50, 0), None);
        assert_eq!(download_progress_pct(50, 200), Some(25));
        assert_eq!(download_progress_pct(300, 200), Some(100));
        assert_eq!(download_progress_pct(u64::MAX, u64::MAX), Some(100));
        assert_eq!(download_progress_pct(u64::MAX / 2, u64::MAX), Some(49));
        assert_eq!(download_progress_pct(u64::MAX - 1, u64::MAX), Some(99));
    }

    #[tokio::test]
    async fn save_json_atomic_cleans_stale_other_pid_tmp_and_keeps_active_peer() {
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-util-atomic-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("updater.json");
        let stale = dir.join(".updater.json.0.99.tmp");
        let fresh_peer = dir.join(".updater.json.999999.1.tmp");
        tokio::fs::write(&stale, b"stale").await.unwrap();
        tokio::fs::write(&fresh_peer, b"in-flight").await.unwrap();
        let old_mtime = SystemTime::now()
            .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();
        save_json_atomic(&target, &serde_json::json!({"ok": true}), "测试")
            .await
            .unwrap();
        assert!(!stale.exists(), "其他进程超期残留的 .tmp 必须自动清理");
        assert!(
            fresh_peer.exists(),
            "其他进程近期修改的在途 .tmp 绝不能被并发误删"
        );
        assert!(target.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "原子落盘 JSON 必须为 0o600 私有权限");
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn save_json_atomic_cleans_stale_same_pid_tmp_and_retries_collision() {
        let dir = std::env::temp_dir().join(format!(
            "mesh-updater-util-pid-reuse-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let target = dir.join("updater.json");
        let my_pid = std::process::id();
        let stale_same_pid = dir.join(format!(".updater.json.{my_pid}.999999.tmp"));
        tokio::fs::write(&stale_same_pid, b"old-pid-reuse")
            .await
            .unwrap();
        let old_mtime = SystemTime::now()
            .checked_sub(STALE_TMP_MAX_AGE + Duration::from_secs(60))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale_same_pid)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();
        // 预先占满前 8 个序号模拟 PID 复用后的近期撞名，验证 create_new 重试能跳过而不删他人文件。
        let fresh_collisions: Vec<_> = (1..=8u64)
            .map(|seq| dir.join(format!(".updater.json.{my_pid}.{seq}.tmp")))
            .collect();
        for p in &fresh_collisions {
            tokio::fs::write(p, b"peer").await.unwrap();
        }
        save_json_atomic(&target, &serde_json::json!({"ok": true}), "测试")
            .await
            .unwrap();
        assert!(
            !stale_same_pid.exists(),
            "同 PID 超期残留（PID 复用场景）必须清理"
        );
        for p in &fresh_collisions {
            assert!(p.exists(), "碰撞的在途临时文件绝不能被误删");
        }
        assert!(target.exists());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
