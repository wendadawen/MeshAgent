//! 同机 Hub 运行态快照（版本、协议号、内嵌归属、实时活跃负载）与旧版内嵌 Hub 空闲平滑重启。

use std::fs::TryLockError;
use std::path::Path;
use std::time::Duration;

use mesh_protocol::HUB_LOCK_FILE;
use mesh_updater::is_newer_version;

use super::{LocalHub, POLL_STEP, proc, stop};

pub(super) fn reject_symlink_data_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err("数据目录不能是符号链接".into()),
        Ok(meta) if !meta.is_dir() => Err("数据目录路径不是目录".into()),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("无法检查数据目录: {err}")),
    }
}

pub(super) fn ensure_private_data_dir(dir: &Path) -> Result<(), String> {
    reject_symlink_data_dir(dir)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|err| format!("无法创建数据目录: {err}"))?;
    Ok(())
}

pub(super) fn remove_server_file_if_safe(dir: &Path) -> Result<(), String> {
    reject_symlink_data_dir(dir)?;
    let server_file = dir.join("server.json");
    match std::fs::remove_file(server_file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("无法清理陈旧 server.json: {err}")),
    }
}

/// 同机 Hub 运行态汇总：供更新器、空闲切新守护与前端状态统一消费。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalHubRuntimeSummary {
    pub running: bool,
    pub pid: Option<u32>,
    pub target: String,
    pub version: Option<String>,
    pub protocol_version: Option<u16>,
    pub embedded: bool,
    pub active_sessions: usize,
    pub active_bg_tasks: usize,
}

impl LocalHubRuntimeSummary {
    /// 当前活跃工作总数（运行/待审批会话 + 托管后台命令/定时器/待投递唤醒）。
    pub fn active_work(&self) -> usize {
        self.active_sessions.saturating_add(self.active_bg_tasks)
    }

    /// 运行中的本机 Hub 是否属于本应用包内嵌拉起且版本号落后于当前桌面端版本。
    pub fn is_outdated_embedded(&self, app_version: &str) -> bool {
        self.running
            && self.embedded
            && self
                .version
                .as_deref()
                .is_some_and(|v| is_newer_version(v, app_version).unwrap_or(false))
    }
}

const LOCK_RELEASE_WAIT: Duration = Duration::from_secs(18);

/// 启动等待数据目录独占锁释放的结果。
pub(super) enum DataLockWait {
    Released,
    BecameReady,
}

/// 非阻塞探测 `<dir>/hub.lock` 是否正被另一个 Hub 实例独占持有（绝不创建文件或跟随软链）。
pub(super) async fn is_hub_lock_held(dir: &Path) -> bool {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if proc::dir_is_symlink(&dir) {
            return false;
        }
        let lock_path = dir.join(HUB_LOCK_FILE);
        let Ok(meta) = std::fs::symlink_metadata(&lock_path) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return false;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            return false;
        };
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        }
    })
    .await
    .unwrap_or(false)
}

impl LocalHub {
    /// 等待正在优雅停机的旧 Hub 释放 `hub.lock`（期间若服务恢复就绪则直接复用，进入更新闸门立即中止）。
    pub(super) async fn wait_data_lock_released(&self, dir: &Path) -> Result<DataLockWait, String> {
        let timeout = self
            .options
            .lock_release_timeout
            .unwrap_or(LOCK_RELEASE_WAIT);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut poll = tokio::time::interval(POLL_STEP);
        loop {
            self.check_updating_abort().await?;
            if !is_hub_lock_held(dir).await {
                return Ok(DataLockWait::Released);
            }
            if self.is_ready(dir).await {
                self.check_updating_abort().await?;
                return Ok(DataLockWait::BecameReady);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("旧版同机 Hub 仍在退出中，请稍后重试".into());
            }
            poll.tick().await;
        }
    }

    /// 读取本机 Hub 当前运行态与实时活跃任务数（不触碰正在运行的进程）。
    pub async fn runtime_summary(&self) -> LocalHubRuntimeSummary {
        let managed_pid = if let Ok(_guard) = self.start_lock.try_lock() {
            let _ = self.reap_exited();
            self.peek_managed_pid()
        } else {
            self.peek_managed_pid()
        };
        let Ok(dir) = self.data_dir() else {
            return LocalHubRuntimeSummary::default();
        };
        let Some(meta) =
            proc::read_ready_server(&dir, self.options.server_bin.as_deref(), managed_pid).await
        else {
            return LocalHubRuntimeSummary::default();
        };
        let activity = proc::read_activity(&dir, meta.pid).await;
        LocalHubRuntimeSummary {
            running: true,
            pid: Some(meta.pid),
            target: proc::tcp_target(&meta),
            version: meta.version,
            protocol_version: meta.protocol_version,
            embedded: meta.embedded,
            active_sessions: activity.active_sessions,
            active_bg_tasks: activity.active_bg_tasks,
        }
    }

    /// 确认旧版内嵌 Hub 仍处于完全空闲状态后，优雅停旧并拉起当前应用包内嵌的新版 Hub。
    ///
    /// - 外部独立 Hub（`embedded == false`）、版本已最新、仍在跑任务或正在安装更新时直接返回 `Ok(false)`；
    /// - 实际完成停旧并成功拉起新版 Hub 时返回 `Ok(true)`。
    pub async fn restart_outdated_embedded_if_idle(
        &self,
        app_version: &str,
    ) -> Result<bool, String> {
        if self.is_updating() {
            return Ok(false);
        }
        let target_pid_and_addr = {
            let _guard = self.start_lock.lock().await;
            if self.is_updating() {
                return Ok(false);
            }
            let dir = self.data_dir()?;
            let _ = self.reap_exited();
            let managed_pid = self.peek_managed_pid();
            let Some(meta) =
                proc::read_ready_server(&dir, self.options.server_bin.as_deref(), managed_pid)
                    .await
            else {
                return Ok(false);
            };
            let version_outdated = meta
                .version
                .as_deref()
                .is_some_and(|v| is_newer_version(v, app_version).unwrap_or(false));
            if !meta.embedded || !version_outdated {
                return Ok(false);
            }
            let activity = proc::read_activity(&dir, meta.pid).await;
            if activity.active_sessions > 0 || activity.active_bg_tasks > 0 {
                return Ok(false);
            }
            let target = proc::tcp_target(&meta);
            let graceful = self.graceful_stop_timeout();
            let managed = self.take_managed_child();
            let expected_bin = self.options.server_bin.clone();
            let expected_pid = meta.pid;
            let stop_res = tokio::task::spawn_blocking(move || {
                if let Some(mut child) = managed
                    && child.id() == expected_pid
                {
                    return stop::terminate_child_gracefully(&mut child, graceful);
                }
                stop::terminate_verified_pid(expected_pid, graceful, || {
                    stop::process_matches_server(
                        expected_pid,
                        expected_bin.as_deref(),
                        proc::server_file_name(),
                    )
                })
            })
            .await
            .map_err(|err| format!("停止旧版内嵌 Hub 失败: {err}"))?;
            match stop_res {
                stop::TerminateOutcome::Stopped | stop::TerminateOutcome::AlreadyExited => {}
                stop::TerminateOutcome::SkippedMismatch => return Ok(false),
                stop::TerminateOutcome::StillAlive => {
                    return Err(format!("旧版内嵌 Hub（PID {expected_pid}）未在时限内退出"));
                }
            }
            if !target.is_empty()
                && !proc::wait_port_released(&target, self.port_release_timeout()).await
            {
                return Err(format!("旧版内嵌 Hub 端口（{target}）未在超时内释放"));
            }
            (expected_pid, meta.version)
        };
        tracing::info!(
            old_pid = target_pid_and_addr.0,
            old_version = ?target_pid_and_addr.1,
            new_version = app_version,
            "旧版内嵌 Hub 已空闲，正在切换为当前应用内嵌的新版 Hub"
        );
        self.start().await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_summary_identifies_outdated_embedded_and_busy_work() {
        let mut s = LocalHubRuntimeSummary {
            running: true,
            pid: Some(1234),
            target: "127.0.0.1:39771".into(),
            version: Some("0.10.4".into()),
            protocol_version: Some(5),
            embedded: true,
            active_sessions: 1,
            active_bg_tasks: 2,
        };
        assert_eq!(s.active_work(), 3);
        assert!(s.is_outdated_embedded("0.10.5"));
        assert!(!s.is_outdated_embedded("0.10.4"));
        assert!(!s.is_outdated_embedded("0.10.3"));

        // 外部独立 Hub 绝不标记为待自动切新。
        s.embedded = false;
        assert!(!s.is_outdated_embedded("0.10.5"));
    }

    #[tokio::test]
    async fn read_activity_validates_pid_and_handles_missing_or_corrupt_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            proc::read_activity(tmp.path(), 100).await,
            proc::HubActivity::default()
        );

        let runtime = tmp.path().join("runtime");
        std::fs::create_dir_all(&runtime).expect("mkdir");
        std::fs::write(
            runtime.join("activity.json"),
            r#"{"pid":100,"active_sessions":2,"active_bg_tasks":3}"#,
        )
        .expect("write");

        let matched = proc::read_activity(tmp.path(), 100).await;
        assert_eq!(matched.active_sessions, 2);
        assert_eq!(matched.active_bg_tasks, 3);

        // PID 不一致的旧残留必须被忽略。
        assert_eq!(
            proc::read_activity(tmp.path(), 999).await,
            proc::HubActivity::default()
        );
    }
}
