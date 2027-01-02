//! 同机 Hub 的启动与状态：探测数据目录、复用健康进程或拉起子进程，并读取首次配对码。
//!
//! 启动 Hub 是「这台机器能运行程序」的能力，不是 Link 特权；停止 Hub 与其它 Link 一样走协议指令。

mod activity;
mod pair;
mod proc;
mod stop;

use activity::{
    DataLockWait, ensure_private_data_dir, reject_symlink_data_dir, remove_server_file_if_safe,
};
pub use activity::{HubState, LocalHubRuntimeSummary};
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
/// 刚拉起的 Hub 只要进程还在就继续等：大版本升级后首次启动要整理几 GB 的旧库，中途停掉会从头再来。
const SPAWN_READY_WAIT: Duration = Duration::from_secs(600);
pub(super) const POLL_STEP: Duration = Duration::from_millis(50);
/// 对齐服务端 `SHUTDOWN_WAIT_TIMEOUT`（16s），预留 2s 收尾余量后再升级强杀。
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(18);
const PORT_RELEASE_WAIT: Duration = Duration::from_secs(2);
const UPDATE_ABORT_MSG: &str = "正在安装更新，暂不启动同机 Hub";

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
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u16>,
    pub embedded: bool,
    /// 读不到 Hub 的任务数时省略，不能当作 0。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_bg_tasks: Option<usize>,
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
    update_stop_gate_count: AtomicUsize,
    update_committed: AtomicBool,
    update_stop_committed: AtomicBool,
}

/// 更新期间的同机 Hub 启动闸门：持有期间阻止 `start()` 拉起旧版 Hub；
/// 仅在停服替换模式（`stop_hub == true`）下中止并停止未就绪托管子进程，保活模式不误杀既有 Hub。
pub struct UpdateGate<'a> {
    hub: &'a LocalHub,
    stop_hub: bool,
}

impl UpdateGate<'_> {
    pub fn commit(self) {
        self.hub.update_committed.store(true, Ordering::Release);
        if self.stop_hub {
            self.hub
                .update_stop_committed
                .store(true, Ordering::Release);
        }
    }
}

impl Drop for UpdateGate<'_> {
    fn drop(&mut self) {
        self.hub.update_gate_count.fetch_sub(1, Ordering::AcqRel);
        if self.stop_hub {
            self.hub
                .update_stop_gate_count
                .fetch_sub(1, Ordering::AcqRel);
        }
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
            update_stop_gate_count: AtomicUsize::new(0),
            update_committed: AtomicBool::new(false),
            update_stop_committed: AtomicBool::new(false),
        }
    }

    /// 进入停服替换更新闸门：停机、安装与重启前阻止 `start()` 复活旧版 Hub。
    pub fn enter_update_gate(&self) -> UpdateGate<'_> {
        self.enter_update_gate_for(false)
    }

    /// 按更新策略进入闸门：`preserve_running_hub == true` 时仅阻止新拉旧版，不中止或强杀既有托管 Hub。
    pub fn enter_update_gate_for(&self, preserve_running_hub: bool) -> UpdateGate<'_> {
        let stop_hub = !preserve_running_hub;
        self.update_gate_count.fetch_add(1, Ordering::AcqRel);
        if stop_hub {
            self.update_stop_gate_count.fetch_add(1, Ordering::AcqRel);
        }
        UpdateGate {
            hub: self,
            stop_hub,
        }
    }

    fn is_updating(&self) -> bool {
        self.update_gate_count.load(Ordering::Acquire) > 0
            || self.update_committed.load(Ordering::Acquire)
    }

    fn is_stopping_for_update(&self) -> bool {
        self.update_stop_gate_count.load(Ordering::Acquire) > 0
            || self.update_stop_committed.load(Ordering::Acquire)
    }

    fn reject_if_updating(&self) -> Result<(), String> {
        if self.is_updating() {
            return Err(UPDATE_ABORT_MSG.into());
        }
        Ok(())
    }

    pub(super) async fn check_updating_abort(&self) -> Result<(), String> {
        if self.is_stopping_for_update() {
            self.stop_managed_async().await;
            return Err(UPDATE_ABORT_MSG.into());
        }
        self.reject_if_updating()
    }

    async fn read_ready_server_meta(&self) -> Option<(PathBuf, proc::ServerFile)> {
        let managed_pid = if let Ok(_guard) = self.start_lock.try_lock() {
            let _ = self.reap_exited();
            self.peek_managed_pid()
        } else {
            self.peek_managed_pid()
        };
        let dir = self.data_dir().ok()?;
        let meta =
            proc::read_ready_server(&dir, self.options.server_bin.as_deref(), managed_pid).await?;
        Some((dir, meta))
    }

    /// 复用单次 `read_ready_server` 直接返回运行中同机 Hub 的 `node_id`（零重复读盘）。
    pub async fn ready_node_id(&self) -> Option<String> {
        let (_, meta) = self.read_ready_server_meta().await?;
        meta.node_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    }

    pub async fn status(&self) -> LocalHubStatus {
        let Some((dir, meta)) = self.read_ready_server_meta().await else {
            return LocalHubStatus {
                supported: true,
                running: false,
                pairing_code: None,
                node_id: None,
                can_quick_connect: false,
                version: None,
                app_version: self.options.app_version.clone(),
                protocol_version: None,
                embedded: false,
                active_sessions: None,
                active_bg_tasks: None,
                auto_upgrade_pending: false,
            };
        };
        let pid = meta.pid;
        let (activity, pairing_code, secret) = tokio::task::spawn_blocking(move || {
            (
                proc::read_activity_blocking(&dir, pid),
                proc::read_pairing_code_blocking(&dir),
                pair::read_local_pair_secret_blocking(&dir),
            )
        })
        .await
        .unwrap_or((None, None, None));
        let (active_sessions, active_bg_tasks, activity_known) = match activity {
            Some(act) => (act.active_sessions, act.active_bg_tasks, true),
            None => (0, 0, false),
        };
        let (node_id, can_quick_connect) = pair::quick_connect_from_meta(&meta, secret);
        let summary = LocalHubRuntimeSummary {
            state: HubState::Running,
            pid: Some(pid),
            target: proc::tcp_target(&meta),
            version: meta.version.clone(),
            protocol_version: meta.protocol_version,
            embedded: meta.embedded,
            active_sessions,
            active_bg_tasks,
            activity_known,
        };
        let auto_upgrade_pending = self
            .options
            .app_version
            .as_deref()
            .is_some_and(|ver| summary.is_outdated_embedded(ver));
        LocalHubStatus {
            supported: true,
            running: true,
            pairing_code,
            node_id,
            can_quick_connect,
            version: meta.version,
            app_version: self.options.app_version.clone(),
            protocol_version: meta.protocol_version,
            embedded: meta.embedded,
            active_sessions: activity_known.then_some(active_sessions),
            active_bg_tasks: activity_known.then_some(active_bg_tasks),
            auto_upgrade_pending,
        }
    }

    /// 启动同机 Hub（已在运行则直接返回），等到可连接为止。
    pub async fn start(&self) -> Result<(), String> {
        if self.is_updating() {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let _guard = self.start_lock.lock().await;
        self.start_locked().await
    }

    /// 在调用方已持有 `self.start_lock` 的前提下启动同机 Hub（供空闲切新原子完成停旧并拉新）。
    pub(super) async fn start_locked(&self) -> Result<(), String> {
        if self.is_updating() {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let dir = self.data_dir()?;
        reject_symlink_data_dir(&dir)?;
        if self.is_ready(&dir).await {
            self.reject_if_updating()?;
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
                if self.is_updating() {
                    if self.is_ready(&dir).await {
                        return Err(UPDATE_ABORT_MSG.into());
                    }
                    self.check_updating_abort().await?;
                }
                if self.reap_exited()?.is_some() || self.peek_managed_pid().is_none() {
                    stopped_managed_pid = self.last_managed_pid().or(tracked_pid);
                    break;
                }
                if self.is_ready(&dir).await {
                    self.reject_if_updating()?;
                    return Ok(());
                }
                poll.tick().await;
            }
            if !self.need_spawn()? {
                if self.is_ready(&dir).await {
                    self.reject_if_updating()?;
                    return Ok(());
                }
                self.check_updating_abort().await?;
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
            let mut lock_watch_pid = None;
            if let Some(meta) = proc::read_server(&dir).await {
                let owns_port = stopped_managed_pid == Some(meta.pid)
                    || proc::is_server_pid_valid(
                        meta.pid,
                        self.options.server_bin.as_deref(),
                        None,
                    )
                    .await;
                if owns_port {
                    lock_watch_pid = Some(meta.pid);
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
                self.wait_data_lock_released(&dir, lock_watch_pid).await?,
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

        let wait = if expected_pid.is_some() {
            SPAWN_READY_WAIT
        } else {
            READY_WAIT
        };
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            if self.is_updating() {
                if self.is_ready(&dir).await {
                    return Err(UPDATE_ABORT_MSG.into());
                }
                if self.is_stopping_for_update() {
                    self.stop_managed_async().await;
                }
                return Err(UPDATE_ABORT_MSG.into());
            }
            if let Some(status) = self.reap_exited()? {
                return Err(format!("同机 Hub 启动后意外退出（{status}）"));
            }
            if let Some(pid) = expected_pid
                && self.peek_managed_pid() != Some(pid)
            {
                return Err("同机 Hub 启动过程中被停止".into());
            }
            if self.is_ready(&dir).await {
                self.reject_if_updating()?;
                return Ok(());
            }
            poll.tick().await;
        }
        self.stop_managed_async().await;
        Err(format!("同机 Hub 未在 {} 秒内就绪", wait.as_secs()))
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
        let pid = child.id();
        self.last_managed_pid.store(pid, Ordering::Release);
        stop::invalidate_pid_cache(pid);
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
                    let pid = proc.id();
                    self.last_managed_pid.store(pid, Ordering::Release);
                    stop::invalidate_pid_cache(pid);
                    Some(status)
                }
                Ok(None) => None,
                Err(_) => {
                    let pid = proc.id();
                    self.last_managed_pid.store(pid, Ordering::Release);
                    stop::invalidate_pid_cache(pid);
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
