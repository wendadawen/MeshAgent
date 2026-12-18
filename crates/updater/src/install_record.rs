//! 更新安装记录持久化与防失败循环守卫。
//!
//! 在触发覆盖安装前将当前版本、目标版本、尝试次数与时间戳原子写入应用配置目录的
//! `updater-install-record.json`。下次启动核对运行版本：
//! - 若 `current >= target_version`，说明升级成功，自动清理记录；
//! - 若 `current < target_version` 且达到重复失败或宽限时间阈值，标记为抑制后台静默循环，
//!   提示用户检查是否位于只读磁盘映像或手动拖入应用程序目录（用户手动检查更新仍可重试）。

use std::cmp::Ordering;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 安装记录文件名（存放于应用配置目录）。
pub const INSTALL_RECORD_FILE_NAME: &str = "updater-install-record.json";

/// 同一目标版本触发多少次安装后仍未推进版本，立即抑制后台静默循环。
pub const MAX_AUTO_INSTALL_ATTEMPTS: u32 = 2;

/// 单次安装尝试后若超过该宽限期仍运行旧版本，视为安装未生效并抑制后台静默循环（10 分钟）。
pub const INSTALL_GRACE_MS: u64 = 10 * 60 * 1000;

/// 落盘的上次更新安装尝试记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallRecord {
    pub from_version: String,
    pub target_version: String,
    pub attempts: u32,
    pub last_attempt_ms: u64,
}

/// 启动或后台检查前对安装记录的核对结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallRecordOutcome {
    /// 无历史记录（或记录损坏已自动移除）。
    None,
    /// 当前运行版本已达到或超过目标版本，历史记录已自动清理。
    ClearedUpgraded { target_version: String },
    /// 当前版本仍低于目标版本且命中防循环阈值，应跳过后台静默弹窗与预下载。
    Suppressed {
        record: InstallRecord,
        message: String,
    },
    /// 存在未完成记录但尚未达到抑制阈值。
    Pending { record: InstallRecord },
}

/// 返回当前 Unix 毫秒时间戳。
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// 构造防循环抑制时展示给用户的中文提示文案。
pub fn format_suppressed_message(target_version: &str) -> String {
    let ver = strip_v_prefix(target_version);
    format!("检测到上次更新至 v{ver} 未生效，请检查应用是否位于只读磁盘映像或手动拖入应用程序目录")
}

/// 零依赖判断 `InstallRecord` 是否满足抑制条件（纯函数，便于跨端与单测复用）。
pub fn is_record_suppressed(record: &InstallRecord, current_version: &str, now_ms: u64) -> bool {
    let Some(ord) = compare_semver(current_version, &record.target_version) else {
        return false;
    };
    if !ord.is_lt() {
        return false;
    }
    record.attempts >= MAX_AUTO_INSTALL_ATTEMPTS
        || (record.attempts >= 1
            && now_ms.saturating_sub(record.last_attempt_ms) >= INSTALL_GRACE_MS)
}

/// 判断后台静默检查发现的 `remote_version` 是否被历史安装记录抑制。
pub fn is_version_suppressed(
    record: &InstallRecord,
    current_version: &str,
    remote_version: &str,
    now_ms: u64,
) -> bool {
    let same_target = compare_semver(remote_version, &record.target_version)
        .is_some_and(Ordering::is_eq)
        || strip_v_prefix(remote_version) == strip_v_prefix(&record.target_version);
    same_target && is_record_suppressed(record, current_version, now_ms)
}

/// 读取配置目录下的安装记录；文件缺失返回 `Ok(None)`，内容损坏时自动删除并自愈返回 `Ok(None)`。
pub async fn load_install_record_in_dir(app_data_dir: Option<&Path>) -> Option<InstallRecord> {
    let path = app_data_dir?.join(INSTALL_RECORD_FILE_NAME);
    load_install_record(&path).await
}

/// 读取指定路径的安装记录；损坏文件会被删除自愈。
pub async fn load_install_record(path: &Path) -> Option<InstallRecord> {
    let bytes = tokio::fs::read(path).await.ok()?;
    match serde_json::from_slice::<InstallRecord>(&bytes) {
        Ok(record) if !record.target_version.trim().is_empty() && record.attempts > 0 => {
            Some(record)
        }
        _ => {
            let _ = tokio::fs::remove_file(path).await;
            None
        }
    }
}

/// 在应用配置目录中原子记录一次安装尝试。
pub async fn record_install_attempt_in_dir(
    app_data_dir: Option<&Path>,
    from_version: &str,
    target_version: &str,
    now_ms: u64,
) -> Result<InstallRecord, String> {
    let dir = app_data_dir.ok_or_else(|| "无法定位应用配置目录".to_owned())?;
    record_install_attempt(
        &dir.join(INSTALL_RECORD_FILE_NAME),
        from_version,
        target_version,
        now_ms,
    )
    .await
}

/// 原子写入安装记录；若目标版本与现有记录一致则累加尝试次数。
pub async fn record_install_attempt(
    path: &Path,
    from_version: &str,
    target_version: &str,
    now_ms: u64,
) -> Result<InstallRecord, String> {
    let prev = load_install_record(path).await;
    let attempts = match prev {
        Some(ref existing)
            if compare_semver(&existing.target_version, target_version)
                .is_some_and(Ordering::is_eq)
                || strip_v_prefix(&existing.target_version) == strip_v_prefix(target_version) =>
        {
            existing.attempts.saturating_add(1)
        }
        _ => 1,
    };
    let record = InstallRecord {
        from_version: from_version.trim().to_owned(),
        target_version: strip_v_prefix(target_version).to_owned(),
        attempts,
        last_attempt_ms: now_ms,
    };
    save_json_atomic(path, &record).await?;
    Ok(record)
}

/// 删除配置目录下的安装记录（升级成功或用户手动清理时调用）。
pub async fn clear_install_record_in_dir(app_data_dir: Option<&Path>) {
    if let Some(dir) = app_data_dir {
        let _ = tokio::fs::remove_file(dir.join(INSTALL_RECORD_FILE_NAME)).await;
    }
}

/// 核对应用配置目录中的安装记录并自动清理已成功升级的记录。
pub async fn evaluate_install_record_in_dir(
    app_data_dir: Option<&Path>,
    current_version: &str,
    now_ms: u64,
) -> InstallRecordOutcome {
    let Some(dir) = app_data_dir else {
        return InstallRecordOutcome::None;
    };
    evaluate_install_record(&dir.join(INSTALL_RECORD_FILE_NAME), current_version, now_ms).await
}

/// 核对指定路径的安装记录并自动清理已成功升级的记录。
pub async fn evaluate_install_record(
    path: &Path,
    current_version: &str,
    now_ms: u64,
) -> InstallRecordOutcome {
    let Some(record) = load_install_record(path).await else {
        return InstallRecordOutcome::None;
    };
    if let Some(ord) = compare_semver(current_version, &record.target_version) {
        if !ord.is_lt() {
            let _ = tokio::fs::remove_file(path).await;
            return InstallRecordOutcome::ClearedUpgraded {
                target_version: record.target_version,
            };
        }
        if is_record_suppressed(&record, current_version, now_ms) {
            let message = format_suppressed_message(&record.target_version);
            return InstallRecordOutcome::Suppressed { record, message };
        }
    } else if strip_v_prefix(current_version) == strip_v_prefix(&record.target_version) {
        let _ = tokio::fs::remove_file(path).await;
        return InstallRecordOutcome::ClearedUpgraded {
            target_version: record.target_version,
        };
    }
    InstallRecordOutcome::Pending { record }
}

async fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    static SAVE_SEQ: AtomicU64 = AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("创建安装记录目录失败: {err}"))?;
    }
    let body =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化安装记录失败: {err}"))?;
    let seq = SAVE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(INSTALL_RECORD_FILE_NAME);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = tokio::fs::write(&tmp, body).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("写入临时安装记录失败: {err}"));
    }
    if let Err(err) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("保存安装记录失败: {err}"));
    }
    Ok(())
}

fn strip_v_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedVersion<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<&'a str>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion<'_>> {
    let clean = strip_v_prefix(raw);
    let without_build = clean.split('+').next()?;
    let (core, pre_str) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre_str {
        Some(raw_pre) if !raw_pre.is_empty() => {
            let items: Vec<&str> = raw_pre.split('.').collect();
            if items.iter().any(|s| s.is_empty()) {
                return None;
            }
            items
        }
        Some(_) => return None,
        None => Vec::new(),
    };
    Some(ParsedVersion {
        major,
        minor,
        patch,
        pre,
    })
}

/// 按 SemVer 2.0.0 优先级规则比较版本号（忽略 `+build` 元数据）。
pub(crate) fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    let va = parse_version(a)?;
    let vb = parse_version(b)?;
    let core_ord = (va.major, va.minor, va.patch).cmp(&(vb.major, vb.minor, vb.patch));
    if !core_ord.is_eq() {
        return Some(core_ord);
    }
    match (va.pre.is_empty(), vb.pre.is_empty()) {
        (true, true) => Some(Ordering::Equal),
        (true, false) => Some(Ordering::Greater),
        (false, true) => Some(Ordering::Less),
        (false, false) => {
            for (ia, ib) in va.pre.iter().zip(vb.pre.iter()) {
                let ord = match (ia.parse::<u64>(), ib.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => ia.cmp(ib),
                };
                if !ord.is_eq() {
                    return Some(ord);
                }
            }
            Some(va.pre.len().cmp(&vb.pre.len()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mesh-updater-install-record-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    #[tokio::test]
    async fn writes_increments_and_suppresses_same_version_loop() {
        let dir = temp_dir("suppress");
        let path = dir.join(INSTALL_RECORD_FILE_NAME);
        let t0 = 1_700_000_000_000_u64;

        let first = record_install_attempt(&path, "0.7.0", "v0.8.0", t0)
            .await
            .unwrap();
        assert_eq!(first.attempts, 1);
        assert_eq!(first.target_version, "0.8.0");
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0 + 1_000).await,
            InstallRecordOutcome::Pending { .. }
        ));
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0 + INSTALL_GRACE_MS).await,
            InstallRecordOutcome::Suppressed { .. }
        ));

        let second = record_install_attempt(&path, "0.7.0", "0.8.0", t0 + 2_000)
            .await
            .unwrap();
        assert_eq!(second.attempts, 2);
        let outcome = evaluate_install_record(&path, "0.7.0", t0 + 3_000).await;
        match outcome {
            InstallRecordOutcome::Suppressed { record, message } => {
                assert_eq!(record.attempts, 2);
                assert!(message.contains("0.8.0"));
                assert!(message.contains("只读磁盘映像"));
                assert!(is_version_suppressed(
                    &record,
                    "0.7.0",
                    "v0.8.0",
                    t0 + 3_000
                ));
                assert!(!is_version_suppressed(
                    &record,
                    "0.7.0",
                    "0.8.1",
                    t0 + 3_000
                ));
            }
            other => panic!("expected Suppressed, got {other:?}"),
        }

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn clears_record_when_upgraded_or_corrupted() {
        let dir = temp_dir("clear");
        let path = dir.join(INSTALL_RECORD_FILE_NAME);
        let t0 = 1_700_000_000_000_u64;

        record_install_attempt(&path, "0.7.0", "0.8.0", t0)
            .await
            .unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "0.8.0", t0 + 5_000).await,
            InstallRecordOutcome::ClearedUpgraded { target_version } if target_version == "0.8.0"
        ));
        assert!(!path.exists());

        // 更高版本同样清理记录
        record_install_attempt(&path, "0.7.0", "0.8.0", t0)
            .await
            .unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "v0.9.0", t0 + 5_000).await,
            InstallRecordOutcome::ClearedUpgraded { .. }
        ));
        assert!(!path.exists());

        // 损坏 JSON 自动删除自愈
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(&path, b"{not valid json").await.unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0).await,
            InstallRecordOutcome::None
        ));
        assert!(!path.exists());

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn semver_precedence_handles_prerelease_and_build_metadata() {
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
        assert_eq!(compare_semver("invalid", "1.0.0"), None);
    }
}
