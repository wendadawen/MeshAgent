//! 同机 Hub 的启动与状态：探测数据目录、复用健康进程或拉起子进程，并读取首次配对码。
//!
//! 启动 Hub 是「这台机器能运行程序」的能力，不是 Link 特权；停止 Hub 与其它 Link 一样走协议指令。

mod activity;
mod pair;
mod proc;
mod stop;

pub use activity::LocalHubRuntimeSummary;
use activity::{
    DataLockWait, ensure_private_data_dir, reject_symlink_data_dir, remove_server_file_if_safe,
};
pub use pair::LocalPairBundle;

#[cfg(windows)]
pub(crate) use stop::CREATE_NO_WINDOW;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;

const READY_WAIT: Duration = Duration::from_secs(15);
pub(super) const POLL_STEP: Duration = Duration::from_millis(50);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const PORT_RELEASE_WAIT: Duration = Duration::from_secs(2);

/// 同机 Hub 状态（`pairing_code` 仅在 Hub 还没有任何 Link 时存在）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHubStatus {
    pub supported: bool,
    pub running: bool,
    pub pairing_code: Option<String>,
    pub node_id: Option<String>,
    pub can_quick_connect: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u16>,
    pub embedded: bool,
    pub active_sessions: usize,
    pub active_bg_tasks: usize,
    pub auto_upgrade_pending: bool,
}

/// 启动选项（生产环境走默认数据目录与端口，集成测试可注入独立目录与随机端口）。
#[derive(Debug, Default, Clone)]
pub struct LocalHubOptions {
    pub data_dir: Option<PathBuf>,
    pub bind_addr: Option<String>,
    pub server_bin: Option<PathBuf>,
    /// 桌面端应用版本号（透传给托管 `mesh-server`，避免改发版号重编后台二进制）。
    pub app_version: Option<String>,
    /// 优雅停止等待超时（默认 `GRACEFUL_STOP_TIMEOUT`，集成测试可注入短超时加速 SIGKILL 升级验证）。
    pub graceful_stop_timeout: Option<Duration>,
    /// 停旧后等待监听端口释放的超时（默认 `PORT_RELEASE_WAIT`，测试可注入短超时）。
    pub port_release_timeout: Option<Duration>,
    /// 停旧后等待数据目录独占锁释放的超时（默认 `LOCK_RELEASE_WAIT`，测试可注入短超时）。
    pub lock_release_timeout: Option<Duration>,
}

/// 已预核验的复用态内嵌 Hub 目标（Unix 附带 inode 标识以兼容 macOS `.app` 整体目录交换）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedReused {
    pid: u32,
    expected_canon: PathBuf,
    #[cfg(unix)]
    file_id: Option<stop::FileId>,
}

/// 更新安装前预解析出的内嵌 Hub 停服计划（避免磁盘覆盖安装包后再反查可执行路径失败）。
#[derive(Debug, Default)]
pub struct EmbeddedStopPlan {
    target: String,
    verified_reused: Option<VerifiedReused>,
}

/// 停止内嵌 Hub 失败时的结构化错误，保留是否已经实际停止过运行中 Hub。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEmbeddedError {
    pub stopped_running: bool,
    pub message: String,
}

impl StopEmbeddedError {
    fn new(stopped_running: bool, message: impl Into<String>) -> Self {
        Self {
            stopped_running,
            message: message.into(),
        }
    }
}

impl fmt::Display for StopEmbeddedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StopEmbeddedError {}

/// 同机 Hub 管理器。
#[derive(Debug)]
pub struct LocalHub {
    options: LocalHubOptions,
    start_lock: tokio::sync::Mutex<()>,
    child: Mutex<Option<Child>>,
    last_managed_pid: AtomicU32,
    update_gate_count: AtomicUsize,
    update_committed: AtomicBool,
}

/// 更新期间的同机 Hub 启动闸门：持有期间阻止 `start()` 拉起旧版 Hub；
/// 析构时自动释放（安装失败或任务取消自动回滚），确认即将重启时调用 `commit()` 保持锁闭直至进程退出。
pub struct UpdateGate<'a> {
    hub: &'a LocalHub,
}

impl UpdateGate<'_> {
    pub fn commit(self) {
        self.hub.update_committed.store(true, Ordering::Release);
    }
}

impl Drop for UpdateGate<'_> {
    fn drop(&mut self) {
        self.hub.update_gate_count.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Default for LocalHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalHub {
    pub fn new() -> Self {
        Self::with_options(LocalHubOptions::default())
    }

    pub fn with_options(options: LocalHubOptions) -> Self {
        Self {
            options,
            start_lock: tokio::sync::Mutex::new(()),
            child: Mutex::new(None),
            last_managed_pid: AtomicU32::new(0),
            update_gate_count: AtomicUsize::new(0),
            update_committed: AtomicBool::new(false),
        }
    }

    /// 进入更新中闸门：停机、安装与重启前阻止 `start()` 复活旧版 Hub。
    pub fn enter_update_gate(&self) -> UpdateGate<'_> {
        self.update_gate_count.fetch_add(1, Ordering::AcqRel);
        UpdateGate { hub: self }
    }

    fn is_updating(&self) -> bool {
        self.update_committed.load(Ordering::Acquire)
            || self.update_gate_count.load(Ordering::Acquire) > 0
    }

    pub(super) async fn check_updating_abort(&self) -> Result<(), String> {
        if self.is_updating() {
            self.stop_managed_async().await;
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        Ok(())
    }

    pub async fn status(&self) -> LocalHubStatus {
        let summary = self.runtime_summary().await;
        let pairing_code = if summary.running
            && let Ok(dir) = self.data_dir()
        {
            proc::read_pairing_code(&dir).await
        } else {
            None
        };
        let (node_id, can_quick_connect) = self.quick_connect_info(summary.running).await;
        let auto_upgrade_pending = self
            .options
            .app_version
            .as_deref()
            .is_some_and(|ver| summary.is_outdated_embedded(ver));
        LocalHubStatus {
            supported: true,
            running: summary.running,
            pairing_code,
            node_id,
            can_quick_connect,
            version: summary.version,
            protocol_version: summary.protocol_version,
            embedded: summary.embedded,
            active_sessions: summary.active_sessions,
            active_bg_tasks: summary.active_bg_tasks,
            auto_upgrade_pending,
        }
    }

    /// 启动同机 Hub（已在运行则直接返回），等到可连接为止。
    pub async fn start(&self) -> Result<(), String> {
        if self.is_updating() {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let _guard = self.start_lock.lock().await;
        if self.is_updating() {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let dir = self.data_dir()?;
        reject_symlink_data_dir(&dir)?;
        if self.is_ready(&dir).await {
            self.check_updating_abort().await?;
            return Ok(());
        }
        ensure_private_data_dir(&dir)?;

        // 若上次拉起的 Hub 已退出（包括已被 status() 回收）或正在收尾退出，保留其 PID 以校验端口释放。
        let mut poll = tokio::time::interval(POLL_STEP);
        let tracked_pid = self.peek_managed_pid().or_else(|| self.last_managed_pid());
        let mut stopped_managed_pid = self.last_managed_pid();
        if self.reap_exited()?.is_some() {
            stopped_managed_pid = self.last_managed_pid().or(tracked_pid);
        }
        if !self.need_spawn()? {
            let wait_exit_until = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < wait_exit_until {
                self.check_updating_abort().await?;
                if self.reap_exited()?.is_some() || self.peek_managed_pid().is_none() {
                    stopped_managed_pid = self.last_managed_pid().or(tracked_pid);
                    break;
                }
                if self.is_ready(&dir).await {
                    self.check_updating_abort().await?;
                    return Ok(());
                }
                poll.tick().await;
            }
            if !self.need_spawn()? {
                self.check_updating_abort().await?;
                if self.is_ready(&dir).await {
                    self.check_updating_abort().await?;
                    return Ok(());
                }
                // server.json 瞬时损坏时托管子进程可能仍健康存活，禁止强杀并重建。
                if matches!(
                    proc::read_server_state(&dir).await,
                    proc::ServerRead::Corrupt
                ) {
                    return Err("同机 Hub 发现文件损坏，托管进程仍在运行，已跳过强杀".into());
                }
                stopped_managed_pid = self
                    .peek_managed_pid()
                    .or_else(|| self.last_managed_pid())
                    .or(tracked_pid);
                self.stop_managed_async().await;
            }
        }

        let mut expected_pid = None;
        if self.need_spawn()? {
            // 仅确认旧进程已完全退出且服务不可达时，才清理陈旧的 server.json；
            // 若等待期间外部 Hub 已就绪，则直接复用，不再重复拉起。
            if self.is_ready(&dir).await {
                if self.is_updating() {
                    return Err("正在安装更新，暂不启动同机 Hub".into());
                }
                return Ok(());
            }
            if self.is_updating() {
                return Err("正在安装更新，暂不启动同机 Hub".into());
            }
            // 仅当 server.json 归属于刚停机的托管进程或仍存活的 mesh-server 时才等待端口释放；
            // 已死亡或非 Hub 进程遗留的陈旧发现文件直接清理，避免无关进程占旧端口永久阻断启动。
            if let Some(meta) = proc::read_server(&dir).await {
                let owns_port = stopped_managed_pid == Some(meta.pid)
                    || proc::is_server_pid_valid(
                        meta.pid,
                        self.options.server_bin.as_deref(),
                        None,
                    )
                    .await;
                if owns_port {
                    let stale_target = proc::tcp_target(&meta);
                    if !stale_target.is_empty()
                        && !proc::wait_port_released(&stale_target, self.port_release_timeout())
                            .await
                    {
                        return Err(format!(
                            "同机 Hub 监听端口（{stale_target}）仍被占用，请稍后重试"
                        ));
                    }
                }
            }
            if matches!(
                self.wait_data_lock_released(&dir).await?,
                DataLockWait::BecameReady
            ) {
                return Ok(());
            }
            if self.is_updating() {
                return Err("正在安装更新，暂不启动同机 Hub".into());
            }
            remove_server_file_if_safe(&dir)?;
            let binary = match &self.options.server_bin {
                Some(path) => path.clone(),
                None => proc::locate_server()?,
            };
            let child = proc::launch(
                &binary,
                &dir,
                self.options.bind_addr.as_deref(),
                self.options.app_version.as_deref(),
            )?;
            expected_pid = Some(child.id());
            self.last_managed_pid.store(0, Ordering::Release);
            *lock_child(&self.child)? = Some(child);
            tracing::info!(path = %binary.display(), "已启动同机 Hub");
        }

        let deadline = tokio::time::Instant::now() + READY_WAIT;
        while tokio::time::Instant::now() < deadline {
            self.check_updating_abort().await?;
            if let Some(status) = self.reap_exited()? {
                return Err(format!("同机 Hub 启动后意外退出（{status}）"));
            }
            if let Some(pid) = expected_pid
                && self.peek_managed_pid() != Some(pid)
            {
                return Err("同机 Hub 启动过程中被停止".into());
            }
            if self.is_ready(&dir).await {
                self.check_updating_abort().await?;
                return Ok(());
            }
            poll.tick().await;
        }
        self.stop_managed_async().await;
        Err(format!("同机 Hub 未在 {} 秒内就绪", READY_WAIT.as_secs()))
    }

    fn graceful_stop_timeout(&self) -> Duration {
        self.options
            .graceful_stop_timeout
            .unwrap_or(GRACEFUL_STOP_TIMEOUT)
    }

    fn port_release_timeout(&self) -> Duration {
        self.options
            .port_release_timeout
            .unwrap_or(PORT_RELEASE_WAIT)
    }

    /// 优雅停止由本桌面端拉起的托管 `mesh-server` 子进程（Unix 先发 `SIGTERM` 等待退出，超时再升级 `SIGKILL`）。
    pub fn stop_managed(&self) {
        if let Some(mut child) = self.take_managed_child() {
            stop::terminate_child_gracefully(&mut child, self.graceful_stop_timeout());
        }
    }

    /// 在阻塞线程池中优雅停止当前托管子进程，避免阻塞 Tokio 工作线程。
    async fn stop_managed_async(&self) {
        let Some(mut child) = self.take_managed_child() else {
            return;
        };
        let timeout = self.graceful_stop_timeout();
        let _ = tokio::task::spawn_blocking(move || {
            stop::terminate_child_gracefully(&mut child, timeout);
        })
        .await;
    }

    /// 在覆盖磁盘安装包之前预解析并核验内嵌 Hub 复用态 PID 与规范路径。
    pub async fn prepare_embedded_stop(&self) -> EmbeddedStopPlan {
        let Ok(dir) = self.data_dir() else {
            return EmbeddedStopPlan::default();
        };
        let meta = proc::read_server(&dir).await;
        let target = meta.as_ref().map(proc::tcp_target).unwrap_or_default();
        let pid = meta.map(|meta| meta.pid);
        let embedded = self.embedded_server_bin();
        let verified_reused = match (pid, embedded) {
            (Some(pid), Some(bin)) => tokio::task::spawn_blocking(move || {
                let canon = std::fs::canonicalize(&bin).ok()?;
                #[cfg(unix)]
                let file_id = stop::file_id_of_path(&canon);
                stop::process_matches_canonical(pid, &canon).then_some(VerifiedReused {
                    pid,
                    expected_canon: canon,
                    #[cfg(unix)]
                    file_id,
                })
            })
            .await
            .ok()
            .flatten(),
            _ => None,
        };
        EmbeddedStopPlan {
            target,
            verified_reused,
        }
    }

    /// 应用内自动更新安装/重启前优雅停止本应用包内嵌的同机 Hub（实时预解析后停服）。
    pub async fn stop_embedded_for_update(&self) -> Result<bool, StopEmbeddedError> {
        let plan = self.prepare_embedded_stop().await;
        self.stop_embedded_with_plan(plan).await
    }

    /// 按预解析的停服计划停止内嵌 Hub：
    /// - 仅在本次实际发信号停掉运行中 Hub 时返回 `Ok(true)`；
    /// - 早已自行退出返回 `Ok(false)`；
    /// - 路径变更/失配未发信号或进程仍存活返回 `Err(stopped_running=false)`；
    /// - 已实际停掉 Hub 但端口释放超时返回 `Err(stopped_running=true)`，供上层决定重启恢复。
    pub async fn stop_embedded_with_plan(
        &self,
        plan: EmbeddedStopPlan,
    ) -> Result<bool, StopEmbeddedError> {
        let _guard = self.start_lock.lock().await;
        let managed = lock_child(&self.child)
            .map_err(|msg| StopEmbeddedError::new(false, msg))?
            .take();
        let graceful_timeout = self.graceful_stop_timeout();
        let verified_reused = plan.verified_reused;
        let (leftover_child, stop_res) = tokio::task::spawn_blocking(move || {
            let mut skipped_pid = None;
            if let Some(mut child) = managed {
                let child_pid = child.id();
                match stop::terminate_child_gracefully(&mut child, graceful_timeout) {
                    stop::TerminateOutcome::Stopped => return (None, Ok(true)),
                    stop::TerminateOutcome::AlreadyExited => skipped_pid = Some(child_pid),
                    stop::TerminateOutcome::StillAlive
                    | stop::TerminateOutcome::SkippedMismatch => {
                        return (Some(child), Err(StopEmbeddedError::new(false, "托管 Hub 未退出")));
                    }
                }
            }
            let Some(reused) = verified_reused else {
                return (None, Ok(false));
            };
            let VerifiedReused {
                pid,
                expected_canon,
                #[cfg(unix)]
                file_id,
            } = reused;
            if skipped_pid == Some(pid) {
                return (None, Ok(false));
            }
            tracing::info!(pid, path = %expected_canon.display(), "升级前优雅停止复用态内嵌同机 Hub");
            match stop::terminate_verified_pid(pid, graceful_timeout, || {
                stop::process_matches_target(
                    pid,
                    &expected_canon,
                    #[cfg(unix)]
                    file_id,
                )
            }) {
                stop::TerminateOutcome::Stopped => (None, Ok(true)),
                stop::TerminateOutcome::AlreadyExited => (None, Ok(false)),
                stop::TerminateOutcome::SkippedMismatch => (
                    None,
                    Err(StopEmbeddedError::new(
                        false,
                        format!("内嵌 Hub（PID {pid}）路径已变更或无法核验，未发送停机信号"),
                    )),
                ),
                stop::TerminateOutcome::StillAlive => (
                    None,
                    Err(StopEmbeddedError::new(
                        false,
                        format!("内嵌 Hub（PID {pid}）未退出"),
                    )),
                ),
            }
        })
        .await
        .map_err(|err| StopEmbeddedError::new(false, format!("停止内嵌 Hub 的任务失败: {err}")))?;
        if let Some(child) = leftover_child {
            *lock_child(&self.child).map_err(|msg| StopEmbeddedError::new(false, msg))? =
                Some(child);
        }
        let stopped = stop_res?;
        if stopped {
            let target = if plan.target.is_empty() {
                match self.data_dir() {
                    Ok(dir) => proc::read_server(&dir)
                        .await
                        .map(|meta| proc::tcp_target(&meta))
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                }
            } else {
                plan.target
            };
            if !target.is_empty()
                && !proc::wait_port_released(&target, self.port_release_timeout()).await
            {
                return Err(StopEmbeddedError::new(
                    true,
                    format!("内嵌 Hub 端口（{target}）未在超时内释放"),
                ));
            }
        }
        Ok(stopped)
    }

    pub(super) async fn is_ready(&self, dir: &Path) -> bool {
        proc::is_ready(
            dir,
            self.options.server_bin.as_deref(),
            self.peek_managed_pid(),
        )
        .await
    }

    /// 仅读取托管子进程 PID，不调用 `try_wait()`，避免吞掉 `start()` 的退出状态。
    fn peek_managed_pid(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(Child::id)
    }

    fn last_managed_pid(&self) -> Option<u32> {
        let pid = self.last_managed_pid.load(Ordering::Acquire);
        (pid != 0).then_some(pid)
    }

    fn take_managed_child(&self) -> Option<Child> {
        let child = self.child.lock().ok().and_then(|mut guard| guard.take())?;
        self.last_managed_pid.store(child.id(), Ordering::Release);
        Some(child)
    }

    fn embedded_server_bin(&self) -> Option<PathBuf> {
        self.options
            .server_bin
            .clone()
            .or_else(proc::beside_current_exe)
    }

    pub fn data_dir(&self) -> Result<PathBuf, String> {
        match &self.options.data_dir {
            Some(custom) => Ok(custom.clone()),
            None => proc::default_data_dir(),
        }
    }

    /// 回收已经退出的子进程句柄，返回退出状态（仍在运行或无子进程时返回 None）。
    fn reap_exited(&self) -> Result<Option<std::process::ExitStatus>, String> {
        let mut child = lock_child(&self.child)?;
        let exited = match child.as_mut() {
            Some(proc) => match proc.try_wait() {
                Ok(Some(status)) => {
                    self.last_managed_pid.store(proc.id(), Ordering::Release);
                    Some(status)
                }
                Ok(None) => None,
                Err(_) => {
                    self.last_managed_pid.store(proc.id(), Ordering::Release);
                    *child = None;
                    return Ok(None);
                }
            },
            None => None,
        };
        if exited.is_some() {
            *child = None;
        }
        Ok(exited)
    }

    /// 已拉起的子进程若已退出（例如被某个 Link 停止）则回收，再判断是否需要重新拉起。
    fn need_spawn(&self) -> Result<bool, String> {
        let _ = self.reap_exited()?;
        Ok(lock_child(&self.child)?.is_none())
    }
}

fn lock_child(
    child: &Mutex<Option<Child>>,
) -> Result<std::sync::MutexGuard<'_, Option<Child>>, String> {
    child.lock().map_err(|_| "同机 Hub 状态锁异常".to_string())
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
