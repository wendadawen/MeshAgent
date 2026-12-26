//! 更新安装记录持久化与防失败循环守卫。
//!
//! 在触发覆盖安装前将当前版本、目标版本、尝试次数与时间戳原子写入应用配置目录的
//! `updater-install-record.json`。下次启动核对运行版本：
//! - 若 `current >= target_version`，说明升级成功，自动清理记录；
//! - 若 `current < target_version` 且达到重复失败或宽限时间阈值，标记为抑制后台静默循环，
//!   提示用户检查是否位于只读磁盘映像或手动拖入应用程序目录（用户手动检查更新仍可重试）。

use std::cmp::Ordering;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::util::{
    RegularFileError, cleanup_stale_tmps, compare_semver, parse_semver, read_regular_file_bounded,
    save_json_atomic, strip_v_prefix,
};

/// 安装记录文件名（存放于应用配置目录）。
const INSTALL_RECORD_FILE_NAME: &str = "updater-install-record.json";

/// 安装记录文件最大读取字节上限。
const MAX_INSTALL_RECORD_BYTES: u64 = 16 * 1024;

/// 进程内序列化安装记录的读改写操作，防止并发调用丢失累加次数或恢复标记。
fn install_record_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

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
    #[serde(default)]
    pub resume_local_hub: bool,
}

impl InstallRecord {
    /// 在应用配置目录中原子记录一次安装尝试，并记录重启后是否需要自动恢复内嵌同机 Hub
    ///（同一目标版本重试且前次已为 `true` 时保留 `true`）。
    pub async fn record_attempt_in_dir(
        app_data_dir: Option<&Path>,
        from_version: &str,
        target_version: &str,
        now_ms: u64,
        resume_local_hub: bool,
    ) -> Result<Self, String> {
        let dir = app_data_dir.ok_or_else(|| "无法定位应用配置目录".to_owned())?;
        record_install_attempt(
            &dir.join(INSTALL_RECORD_FILE_NAME),
            from_version,
            target_version,
            now_ms,
            resume_local_hub,
        )
        .await
    }
}

/// 启动或后台检查前对安装记录的核对结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallRecordOutcome {
    /// 无历史记录（或记录损坏已自动移除）。
    None,
    /// 当前运行版本已达到或超过目标版本，历史记录已自动清理。
    ClearedUpgraded {
        target_version: String,
        resume_local_hub: bool,
    },
    /// 当前版本仍低于目标版本且命中防循环阈值，应跳过后台静默弹窗与预下载。
    Suppressed {
        record: InstallRecord,
        message: String,
        resume_local_hub: bool,
    },
    /// 存在未完成记录但尚未达到抑制阈值。
    Pending {
        record: InstallRecord,
        resume_local_hub: bool,
    },
}

impl InstallRecordOutcome {
    /// 返回本次启动核对一次性消费出的「重启后自动恢复同机 Hub」标记。
    pub const fn resume_local_hub(&self) -> bool {
        match self {
            Self::None => false,
            Self::ClearedUpgraded {
                resume_local_hub, ..
            }
            | Self::Suppressed {
                resume_local_hub, ..
            }
            | Self::Pending {
                resume_local_hub, ..
            } => *resume_local_hub,
        }
    }
}

/// 返回当前 Unix 毫秒时间戳。
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// 构造防循环抑制时展示给用户的中文提示文案（按平台区分 macOS 与其他桌面平台引导）。
pub fn format_suppressed_message(target_version: &str) -> String {
    let ver = strip_v_prefix(target_version);
    if cfg!(target_os = "macos") {
        format!(
            "检测到上次更新至 v{ver} 未生效，请检查应用是否位于只读磁盘映像或手动拖入应用程序目录"
        )
    } else {
        format!("检测到上次更新至 v{ver} 未生效，请检查安装目录写权限或手动覆盖安装")
    }
}

/// 零依赖判断 `InstallRecord` 是否满足抑制条件（纯函数，便于跨端与单测复用）。
fn is_record_suppressed(record: &InstallRecord, current_version: &str, now_ms: u64) -> bool {
    let Some(ord) = compare_semver(current_version, &record.target_version) else {
        return false;
    };
    if !ord.is_lt() {
        return false;
    }
    record.attempts >= MAX_AUTO_INSTALL_ATTEMPTS
        || (record.attempts >= 1
            // 使用绝对差值判定宽限期，防止墙钟大幅回拨时 `saturating_sub` 恒为 0 而永久冻结防循环抑制。
            && now_ms.abs_diff(record.last_attempt_ms) >= INSTALL_GRACE_MS)
}

/// 判断后台静默检查发现的 `remote_version` 是否被历史安装记录抑制。
pub fn is_version_suppressed(
    record: &InstallRecord,
    current_version: &str,
    remote_version: &str,
    now_ms: u64,
) -> bool {
    compare_semver(remote_version, &record.target_version).is_some_and(Ordering::is_eq)
        && is_record_suppressed(record, current_version, now_ms)
}

/// 读取配置目录下的安装记录；文件缺失或内容损坏时自动删除并自愈返回 `None`。
pub async fn load_install_record_in_dir(app_data_dir: Option<&Path>) -> Option<InstallRecord> {
    let path = app_data_dir?.join(INSTALL_RECORD_FILE_NAME);
    load_install_record(&path).await
}

/// 校验安装记录字段完整性：`from_version` 与 `target_version` 均须为合法 SemVer、目标严格高于来源且 `attempts > 0`。
fn is_valid_install_record(record: &InstallRecord) -> bool {
    let (Ok(from_ver), Ok(target_ver)) = (
        parse_semver(&record.from_version),
        parse_semver(&record.target_version),
    ) else {
        return false;
    };
    record.attempts > 0 && target_ver.cmp_precedence(&from_ver).is_gt()
}

/// 读取指定路径的安装记录；损坏或版本号倒挂的常规文件会被删除自愈（拒绝跟随软链/硬链）。
async fn load_install_record(path: &Path) -> Option<InstallRecord> {
    cleanup_stale_tmps(path).await;
    let bytes = match read_regular_file_bounded(path, MAX_INSTALL_RECORD_BYTES).await {
        Ok(bytes) => bytes,
        Err(RegularFileError::NotFound) => return None,
        Err(RegularFileError::Unsafe(reason)) => {
            tracing::warn!(path = %path.display(), reason = %reason, "拒绝读取不安全的安装记录文件");
            return None;
        }
        Err(RegularFileError::Io(err)) => {
            tracing::warn!(path = %path.display(), error = %err, "读取安装记录文件失败");
            return None;
        }
    };
    match serde_json::from_slice::<InstallRecord>(&bytes) {
        Ok(record) if is_valid_install_record(&record) => Some(record),
        _ => {
            if let Err(err) = tokio::fs::remove_file(path).await
                && err.kind() != ErrorKind::NotFound
            {
                tracing::warn!(path = %path.display(), error = %err, "清理损坏安装记录文件失败");
            }
            None
        }
    }
}

/// 原子写入安装记录；入口严格校验 `from_version` 与 `target_version` 为合法 SemVer 2.0.0 且目标版本严格高于当前版本，
/// 与现有记录同目标版本时累加尝试次数；切换目标版本时重置次数但仍保留尚未消费的 `resume_local_hub`。
async fn record_install_attempt(
    path: &Path,
    from_version: &str,
    target_version: &str,
    now_ms: u64,
    resume_local_hub: bool,
) -> Result<InstallRecord, String> {
    let from_ver =
        parse_semver(from_version).map_err(|err| format!("安装记录当前版本无效: {err}"))?;
    let target_ver =
        parse_semver(target_version).map_err(|err| format!("安装记录目标版本无效: {err}"))?;
    if !target_ver.cmp_precedence(&from_ver).is_gt() {
        return Err(format!(
            "安装记录目标版本 `{target_version}` 必须高于当前版本 `{from_version}`"
        ));
    }
    let normalized_from = strip_v_prefix(from_version).to_owned();
    let normalized_target = strip_v_prefix(target_version).to_owned();
    let _guard = install_record_lock().lock().await;
    let prev = load_install_record(path).await;
    let (attempts, prev_resume) = match prev {
        Some(ref existing)
            if compare_semver(&existing.target_version, &normalized_target)
                .is_some_and(Ordering::is_eq) =>
        {
            (
                existing.attempts.saturating_add(1),
                existing.resume_local_hub,
            )
        }
        Some(ref existing) => (1, existing.resume_local_hub),
        None => (1, false),
    };
    let record = InstallRecord {
        from_version: normalized_from,
        target_version: normalized_target,
        attempts,
        last_attempt_ms: now_ms,
        resume_local_hub: resume_local_hub || prev_resume,
    };
    save_json_atomic(path, &record, "安装记录").await?;
    Ok(record)
}

/// 恢复指定路径的安装记录（此前无记录则删除当前记录）并返回真实 I/O 结果。
async fn restore_install_record(
    path: &Path,
    previous: Option<&InstallRecord>,
) -> Result<(), String> {
    let _guard = install_record_lock().lock().await;
    let Some(prev) = previous else {
        return match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("删除安装记录失败: {err}")),
        };
    };
    save_json_atomic(path, prev, "安装记录").await
}

/// 安装失败时恢复本轮尝试前的历史安装记录（此前无记录则删除当前记录），失败时记录告警日志。
pub async fn restore_install_record_in_dir(
    app_data_dir: Option<&Path>,
    previous: Option<&InstallRecord>,
) {
    let Some(dir) = app_data_dir else {
        return;
    };
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    if let Err(err) = restore_install_record(&path, previous).await {
        tracing::warn!(path = %path.display(), error = %err, "恢复历史安装记录失败");
    }
}

/// 核对应用配置目录中的安装记录并自动清理已成功升级或损坏的记录。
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

/// 核对指定路径的安装记录并自动清理已成功升级或损坏记录，同时一次性消费 `resume_local_hub`；
/// 只读目录等导致清理或落盘失败时显式告警，避免误报 `ClearedUpgraded` 或反复消费 `resume_local_hub`。
async fn evaluate_install_record(
    path: &Path,
    current_version: &str,
    now_ms: u64,
) -> InstallRecordOutcome {
    let _guard = install_record_lock().lock().await;
    let Some(mut record) = load_install_record(path).await else {
        return InstallRecordOutcome::None;
    };
    let Some(ord) = compare_semver(current_version, &record.target_version) else {
        tracing::warn!(
            current_version,
            target_version = %record.target_version,
            "当前运行版本号不是合法 SemVer，保留磁盘安装记录等待下次核对"
        );
        return InstallRecordOutcome::None;
    };
    let mut resume_local_hub = record.resume_local_hub;
    if !ord.is_lt() {
        if let Err(err) = tokio::fs::remove_file(path).await
            && err.kind() != ErrorKind::NotFound
        {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "清理已升级的安装记录失败，避免误报已清理或重复消费恢复标记"
            );
            return InstallRecordOutcome::None;
        }
        return InstallRecordOutcome::ClearedUpgraded {
            target_version: record.target_version,
            resume_local_hub,
        };
    }
    if record.resume_local_hub {
        record.resume_local_hub = false;
        if let Err(err) = save_json_atomic(path, &record, "安装记录").await {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "持久消费 resume_local_hub 标记失败，本次抑制自动恢复以防只读目录反复触发"
            );
            record.resume_local_hub = true;
            resume_local_hub = false;
        }
    }
    if is_record_suppressed(&record, current_version, now_ms) {
        let message = format_suppressed_message(&record.target_version);
        return InstallRecordOutcome::Suppressed {
            record,
            message,
            resume_local_hub,
        };
    }
    InstallRecordOutcome::Pending {
        record,
        resume_local_hub,
    }
}

#[cfg(test)]
#[path = "install_record_tests.rs"]
mod tests;
