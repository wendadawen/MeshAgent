//! 更新安装记录持久化与防失败循环守卫。
//!
//! 在触发覆盖安装前将当前版本、目标版本、尝试次数与时间戳原子写入应用配置目录的
//! `updater-install-record.json`。下次启动核对运行版本：
//! - 若 `current >= target_version`，说明升级成功，自动清理记录；
//! - 若 `current < target_version` 且达到重复失败或宽限时间阈值，标记为抑制后台静默循环，
//!   提示用户检查是否位于只读磁盘映像或手动拖入应用程序目录（用户手动检查更新仍可重试）。

use std::cmp::Ordering;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::util::{
    cleanup_stale_tmps, compare_semver, parse_semver, save_json_atomic, strip_v_prefix,
};

/// 安装记录文件名（存放于应用配置目录）。
const INSTALL_RECORD_FILE_NAME: &str = "updater-install-record.json";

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
            && now_ms.saturating_sub(record.last_attempt_ms) >= INSTALL_GRACE_MS)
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

/// 读取指定路径的安装记录；损坏或含非法 SemVer 的文件会被删除自愈。
async fn load_install_record(path: &Path) -> Option<InstallRecord> {
    cleanup_stale_tmps(path).await;
    let bytes = tokio::fs::read(path).await.ok()?;
    match serde_json::from_slice::<InstallRecord>(&bytes) {
        Ok(record) if parse_semver(&record.target_version).is_ok() && record.attempts > 0 => {
            Some(record)
        }
        _ => {
            let _ = tokio::fs::remove_file(path).await;
            None
        }
    }
}

/// 原子写入安装记录；入口严格校验 `from_version` 与 `target_version` 为合法 SemVer 2.0.0 且目标版本严格高于当前版本，
/// 与现有记录同目标版本时累加尝试次数并保留 `resume_local_hub`。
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
        _ => (1, false),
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

/// 安装失败时恢复本轮尝试前的历史安装记录（此前无记录则删除当前记录），复用单一原子落盘真源。
pub async fn restore_install_record_in_dir(
    app_data_dir: Option<&Path>,
    previous: Option<&InstallRecord>,
) {
    let Some(dir) = app_data_dir else {
        return;
    };
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    let Some(prev) = previous else {
        let _ = tokio::fs::remove_file(path).await;
        return;
    };
    let _ = save_json_atomic(&path, prev, "安装记录").await;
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

/// 核对指定路径的安装记录并自动清理已成功升级或版本号不可解析的损坏记录，同时一次性消费 `resume_local_hub`。
async fn evaluate_install_record(
    path: &Path,
    current_version: &str,
    now_ms: u64,
) -> InstallRecordOutcome {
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
    let resume_local_hub = record.resume_local_hub;
    if !ord.is_lt() {
        let _ = tokio::fs::remove_file(path).await;
        return InstallRecordOutcome::ClearedUpgraded {
            target_version: record.target_version,
            resume_local_hub,
        };
    }
    if record.resume_local_hub {
        record.resume_local_hub = false;
        let _ = save_json_atomic(path, &record, "安装记录").await;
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

        let first = record_install_attempt(&path, "0.7.0", "v0.8.0", t0, false)
            .await
            .unwrap();
        assert_eq!(first.attempts, 1);
        assert_eq!(first.target_version, "0.8.0");
        assert!(!first.resume_local_hub);
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0 + 1_000).await,
            InstallRecordOutcome::Pending { .. }
        ));
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0 + INSTALL_GRACE_MS).await,
            InstallRecordOutcome::Suppressed { .. }
        ));

        let second = record_install_attempt(&path, "0.7.0", "0.8.0", t0 + 2_000, false)
            .await
            .unwrap();
        assert_eq!(second.attempts, 2);
        let outcome = evaluate_install_record(&path, "0.7.0", t0 + 3_000).await;
        match outcome {
            InstallRecordOutcome::Suppressed {
                record,
                message,
                resume_local_hub,
            } => {
                assert_eq!(record.attempts, 2);
                assert!(!resume_local_hub);
                assert!(message.contains("0.8.0"));
                if cfg!(target_os = "macos") {
                    assert!(message.contains("只读磁盘映像"));
                } else {
                    assert!(message.contains("安装目录写权限"));
                }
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

        record_install_attempt(&path, "0.7.0", "0.8.0", t0, false)
            .await
            .unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "0.8.0", t0 + 5_000).await,
            InstallRecordOutcome::ClearedUpgraded { target_version, resume_local_hub: false } if target_version == "0.8.0"
        ));
        assert!(!path.exists());

        // 更高版本同样清理记录
        record_install_attempt(&path, "0.7.0", "0.8.0", t0, false)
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

        // 含非法 SemVer 的损坏记录自动删除自愈，不得永久卡在 Pending
        tokio::fs::write(
            &path,
            br#"{"fromVersion":"0.7.0","targetVersion":"01.02.03","attempts":1,"lastAttemptMs":1}"#,
        )
        .await
        .unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0).await,
            InstallRecordOutcome::None
        ));
        assert!(!path.exists());

        // 入口必须拒绝空字符串与违反 SemVer 2.0.0 的目标版本
        for bad in ["", "   ", "01.02.03", "+1.0.0", "1.0.0+", "not-semver"] {
            assert!(
                record_install_attempt(&path, "0.7.0", bad, t0, false)
                    .await
                    .is_err(),
                "必须拒绝非法目标版本: {bad:?}"
            );
        }

        // 非法当前版本、相等版本或降级目标版本都不得写入或覆盖既有抑制记录
        let suppressed = record_install_attempt(&path, "0.7.0", "0.9.0", t0, true)
            .await
            .unwrap();
        for (from, target) in [
            ("not-semver", "0.9.0"),
            ("", "0.9.0"),
            ("0.8.0", "0.8.0"),
            ("0.8.0", "0.7.0"),
            ("0.8.0+build.1", "0.8.0+build.2"),
        ] {
            assert!(
                record_install_attempt(&path, from, target, t0 + 1, false)
                    .await
                    .is_err(),
                "必须拒绝非法或非升级安装记录: {from:?} -> {target:?}"
            );
        }
        assert_eq!(load_install_record(&path).await, Some(suppressed.clone()));

        // 调用方传非 SemVer current_version 时，严禁删除磁盘上合法的安装记录（含 resume_local_hub）
        assert_eq!(
            evaluate_install_record(&path, "not-semver", t0 + 2).await,
            InstallRecordOutcome::None
        );
        assert_eq!(load_install_record(&path).await, Some(suppressed));

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn resume_local_hub_persists_across_same_version_retry_and_consumes_once() {
        let dir = temp_dir("resume-hub");
        let path = dir.join(INSTALL_RECORD_FILE_NAME);
        let t0 = 1_700_000_000_000_u64;

        // 1. 首次停掉内嵌 Hub 记录 resume_local_hub=true，落盘可读回，同版本重试传 false 仍保持 true。
        let first = InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "v0.8.0", t0, true)
            .await
            .unwrap();
        assert_eq!(first.attempts, 1);
        assert!(first.resume_local_hub);
        assert_eq!(load_install_record_in_dir(Some(&dir)).await, Some(first));

        let retry =
            InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.8.0", t0 + 1_000, false)
                .await
                .unwrap();
        assert_eq!(retry.attempts, 2);
        assert!(retry.resume_local_hub);

        // 2. 升级生效后清理记录并一次性带出 resume_local_hub=true；再次核对返回 false。
        let upgraded = evaluate_install_record_in_dir(Some(&dir), "0.8.0", t0 + 2_000).await;
        assert!(upgraded.resume_local_hub());
        assert!(matches!(
            upgraded,
            InstallRecordOutcome::ClearedUpgraded {
                ref target_version,
                resume_local_hub: true,
            } if target_version == "0.8.0"
        ));
        assert!(!path.exists());
        let second_eval = evaluate_install_record_in_dir(Some(&dir), "0.8.0", t0 + 3_000).await;
        assert_eq!(second_eval, InstallRecordOutcome::None);
        assert!(!second_eval.resume_local_hub());

        // 3. 若升级未生效（Pending），首次核对消费 resume_local_hub=true 并落盘清零，后续重启不再重复消费。
        InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.8.0", t0, true)
            .await
            .unwrap();
        let pending_once = evaluate_install_record_in_dir(Some(&dir), "0.7.0", t0 + 500).await;
        assert!(pending_once.resume_local_hub());
        let persisted = load_install_record_in_dir(Some(&dir)).await.unwrap();
        assert!(!persisted.resume_local_hub);
        let pending_twice = evaluate_install_record_in_dir(Some(&dir), "0.7.0", t0 + 600).await;
        assert!(!pending_twice.resume_local_hub());

        // 4. 切换新目标版本且本次未停 Hub 时不继承旧版本的标记；缺省字段旧 JSON 反序列化默认为 false。
        let switched =
            InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.9.0", t0 + 900, false)
                .await
                .unwrap();
        assert_eq!(switched.attempts, 1);
        assert!(!switched.resume_local_hub);
        tokio::fs::write(
            &path,
            br#"{"fromVersion":"0.7.0","targetVersion":"0.8.0","attempts":1,"lastAttemptMs":10}"#,
        )
        .await
        .unwrap();
        assert!(!load_install_record(&path).await.unwrap().resume_local_hub);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
