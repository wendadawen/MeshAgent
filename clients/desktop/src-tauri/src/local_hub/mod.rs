//! 同机 Hub 的启动与状态：探测数据目录、复用健康进程或拉起子进程，并读取首次配对码。
//!
//! 启动 Hub 是「这台机器能运行程序」的能力，不是 Link 特权；停止 Hub 与其它 Link 一样走协议指令。

mod proc;
mod stop;

#[cfg(windows)]
pub(crate) use stop::CREATE_NO_WINDOW;

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;

const READY_WAIT: Duration = Duration::from_secs(15);
const POLL_STEP: Duration = Duration::from_millis(50);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const PORT_RELEASE_WAIT: Duration = Duration::from_secs(2);

/// 同机 Hub 状态（`pairing_code` 仅在 Hub 还没有任何 Link 时存在）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHubStatus {
    pub supported: bool,
    pub running: bool,
    pub pairing_code: Option<String>,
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
}

/// 更新安装前预解析出的内嵌 Hub 停服计划（避免磁盘覆盖安装包后再反查可执行路径失败）。
#[derive(Debug, Default)]
pub struct EmbeddedStopPlan {
    target: String,
    verified_reused: Option<(u32, PathBuf)>,
}

/// 同机 Hub 管理器。
#[derive(Debug)]
pub struct LocalHub {
    options: LocalHubOptions,
    start_lock: tokio::sync::Mutex<()>,
    child: Mutex<Option<Child>>,
    updating: AtomicBool,
}

/// 更新期间的同机 Hub 启动闸门：持有期间阻止 `start()` 拉起旧版 Hub；
/// 析构时自动释放（安装失败或任务取消自动回滚），确认即将重启时调用 `commit()` 保持锁闭直至进程退出。
pub struct UpdateGate<'a> {
    hub: &'a LocalHub,
    committed: bool,
}

impl UpdateGate<'_> {
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for UpdateGate<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.hub.updating.store(false, Ordering::Release);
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
            updating: AtomicBool::new(false),
        }
    }

    /// 进入更新中闸门：停机、安装与重启前阻止 `start()` 复活旧版 Hub。
    pub fn enter_update_gate(&self) -> UpdateGate<'_> {
        self.updating.store(true, Ordering::Release);
        UpdateGate {
            hub: self,
            committed: false,
        }
    }

    #[cfg(test)]
    fn is_updating(&self) -> bool {
        self.updating.load(Ordering::Acquire)
    }

    pub async fn status(&self) -> LocalHubStatus {
        let managed_pid = if let Ok(_guard) = self.start_lock.try_lock() {
            let _ = self.reap_exited();
            self.managed_pid()
        } else {
            self.peek_managed_pid()
        };
        let Ok(dir) = self.data_dir() else {
            return LocalHubStatus {
                supported: true,
                running: false,
                pairing_code: None,
            };
        };
        let running = proc::is_ready(&dir, self.options.server_bin.as_deref(), managed_pid).await;
        let pairing_code = if running {
            proc::read_pairing_code(&dir).await
        } else {
            None
        };
        LocalHubStatus {
            supported: true,
            running,
            pairing_code,
        }
    }

    /// 启动同机 Hub（已在运行则直接返回），等到可连接为止。
    pub async fn start(&self) -> Result<(), String> {
        if self.updating.load(Ordering::Acquire) {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let _guard = self.start_lock.lock().await;
        if self.updating.load(Ordering::Acquire) {
            return Err("正在安装更新，暂不启动同机 Hub".into());
        }
        let dir = self.data_dir()?;
        if self.is_ready(&dir).await {
            return Ok(());
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| format!("无法创建数据目录: {err}"))?;

        // 若上次拉起的 Hub 正在收尾退出（如刚收到 StopHub），先等待其彻底退出；超时仍未就绪则强制终止再重启。
        let mut poll = tokio::time::interval(POLL_STEP);
        let mut stopped_managed_pid = None;
        if !self.need_spawn()? {
            let tracked_pid = self.managed_pid();
            let wait_exit_until = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < wait_exit_until {
                if self.is_ready(&dir).await {
                    return Ok(());
                }
                if self.reap_exited()?.is_some() {
                    stopped_managed_pid = tracked_pid;
                    break;
                }
                poll.tick().await;
            }
            if !self.need_spawn()? {
                if self.is_ready(&dir).await {
                    return Ok(());
                }
                stopped_managed_pid = self.managed_pid().or(tracked_pid);
                self.stop_managed_async().await;
            }
        }

        if self.need_spawn()? {
            // 仅确认旧进程已完全退出且服务不可达时，才清理陈旧的 server.json；
            // 若等待期间外部 Hub 已就绪，则直接复用，不再重复拉起。
            if self.is_ready(&dir).await {
                return Ok(());
            }
            if self.updating.load(Ordering::Acquire) {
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
            if self.updating.load(Ordering::Acquire) {
                return Err("正在安装更新，暂不启动同机 Hub".into());
            }
            let _ = tokio::fs::remove_file(dir.join("server.json")).await;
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
            *lock_child(&self.child)? = Some(child);
            tracing::info!(path = %binary.display(), "已启动同机 Hub");
        }

        let deadline = tokio::time::Instant::now() + READY_WAIT;
        while tokio::time::Instant::now() < deadline {
            if self.is_ready(&dir).await {
                return Ok(());
            }
            if let Some(status) = self.reap_exited()? {
                return Err(format!("同机 Hub 启动后意外退出（{status}）"));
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
                stop::process_matches_canonical(pid, &canon).then_some((pid, canon))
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
    pub async fn stop_embedded_for_update(&self) -> Result<bool, String> {
        let plan = self.prepare_embedded_stop().await;
        self.stop_embedded_with_plan(plan).await
    }

    /// 按预解析的停服计划停止内嵌 Hub：若托管子进程未退出，放回 `Child` 句柄绝不泄漏。
    pub async fn stop_embedded_with_plan(&self, plan: EmbeddedStopPlan) -> Result<bool, String> {
        let _guard = self.start_lock.lock().await;
        let managed = lock_child(&self.child)?.take();
        let graceful_timeout = self.graceful_stop_timeout();
        let verified_reused = plan.verified_reused;
        let (leftover_child, stop_res) = tokio::task::spawn_blocking(move || {
            if let Some(mut child) = managed {
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        stop::terminate_child_gracefully(&mut child, graceful_timeout);
                        return match child.try_wait() {
                            Ok(Some(_)) => (None, Ok(true)),
                            Ok(None) => (Some(child), Err("托管 Hub 未退出".to_owned())),
                            Err(err) => {
                                (Some(child), Err(format!("确认托管 Hub 退出失败: {err}")))
                            }
                        };
                    }
                    Err(err) => return (Some(child), Err(err.to_string())),
                }
            }
            let Some((pid, expected_canon)) = verified_reused else {
                return (None, Ok(false));
            };
            tracing::info!(pid, path = %expected_canon.display(), "升级前优雅停止复用态内嵌同机 Hub");
            stop::terminate_pid_gracefully(pid, &expected_canon, graceful_timeout);
            if stop::is_pid_alive(pid) && stop::process_matches_canonical(pid, &expected_canon) {
                return (None, Err(format!("内嵌 Hub（PID {pid}）未退出")));
            }
            (None, Ok(true))
        })
        .await
        .map_err(|err| format!("停止内嵌 Hub 的任务失败: {err}"))?;
        if let Some(child) = leftover_child {
            *lock_child(&self.child)? = Some(child);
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
                return Err(format!("内嵌 Hub 端口（{target}）未在超时内释放"));
            }
        }
        Ok(stopped)
    }

    async fn is_ready(&self, dir: &Path) -> bool {
        proc::is_ready(dir, self.options.server_bin.as_deref(), self.managed_pid()).await
    }

    /// 仅读取托管子进程 PID，不调用 `try_wait()`，避免未持 `start_lock` 时吞掉 `start()` 的退出状态。
    fn peek_managed_pid(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(Child::id)
    }

    fn managed_pid(&self) -> Option<u32> {
        let mut guard = self.child.lock().ok()?;
        let child = guard.as_mut()?;
        match child.try_wait() {
            Ok(None) => Some(child.id()),
            Ok(Some(_)) | Err(_) => {
                *guard = None;
                None
            }
        }
    }

    fn take_managed_child(&self) -> Option<Child> {
        self.child.lock().ok().and_then(|mut guard| guard.take())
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
                Ok(Some(status)) => Some(status),
                Ok(None) => None,
                Err(_) => {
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
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_without_a_live_hub_does_not_request_restart() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let bin = dir.path().join("embedded");
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_owned()),
            server_bin: Some(bin.clone()),
            ..Default::default()
        });
        assert_eq!(hub.embedded_server_bin(), Some(bin));
        assert!(hub.need_spawn()?);
        assert!(!hub.stop_embedded_for_update().await?);
        assert!(hub.need_spawn()?);
        Ok(())
    }

    #[tokio::test]
    async fn update_gate_blocks_start_and_rolls_back_on_drop() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_owned()),
            server_bin: Some(dir.path().join("missing-server")),
            ..Default::default()
        });
        let gate = hub.enter_update_gate();
        assert!(hub.is_updating());
        let blocked = hub.start().await.expect_err("更新期间应拒绝启动旧版 Hub");
        assert!(blocked.contains("更新"));
        drop(gate);
        assert!(!hub.is_updating());

        let committed = hub.enter_update_gate();
        committed.commit();
        assert!(hub.is_updating());
        assert!(hub.start().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn stale_server_file_with_dead_or_unrelated_pid_never_blocks_start() -> Result<(), String>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| err.to_string())?;
        let addr = listener.local_addr().map_err(|err| err.to_string())?;
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        for pid in [99_999_999_u32, std::process::id()] {
            let stale =
                format!(r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{pid}}}"#);
            std::fs::write(dir.path().join("server.json"), stale).map_err(|err| err.to_string())?;

            let hub = LocalHub::with_options(LocalHubOptions {
                data_dir: Some(dir.path().to_owned()),
                server_bin: Some(dir.path().join("missing-server")),
                port_release_timeout: Some(Duration::from_millis(80)),
                ..Default::default()
            });
            let err = hub
                .start()
                .await
                .expect_err("应跳过陈旧端口文件并继续尝试拉起缺失的测试二进制");
            assert!(
                err.contains("无法启动同机 Hub"),
                "陈旧发现文件不应以端口占用阻断启动: {err}"
            );
            assert!(
                !dir.path().join("server.json").exists(),
                "已死亡或无关 PID 的陈旧 server.json 应被清理"
            );
        }
        drop(listener);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_does_not_reap_exited_child_while_start_lock_is_held() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_owned()),
            ..Default::default()
        });
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .map_err(|err| err.to_string())?;
        let pid = child.id();
        *lock_child(&hub.child)? = Some(child);

        // 等待子进程变为可回收状态，但不要提前收割。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while stop::is_pid_alive(pid) && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }

        let guard = hub.start_lock.lock().await;
        let status = hub.status().await;
        assert!(!status.running);
        assert_eq!(hub.peek_managed_pid(), Some(pid));
        drop(guard);

        let reaped = hub
            .reap_exited()?
            .ok_or("status 不应吞掉已退出子进程状态")?;
        assert_eq!(reaped.code(), Some(7));
        Ok(())
    }
}
