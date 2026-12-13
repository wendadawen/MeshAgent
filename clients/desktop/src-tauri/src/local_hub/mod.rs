//! 同机 Hub 的启动与状态：探测数据目录、复用健康进程或拉起子进程，并读取首次配对码。
//!
//! 启动 Hub 是「这台机器能运行程序」的能力，不是 Link 特权；停止 Hub 与其它 Link 一样走协议指令。

mod proc;

use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

const READY_WAIT: Duration = Duration::from_secs(15);
const POLL_STEP: Duration = Duration::from_millis(50);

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
}

/// 同机 Hub 管理器。
#[derive(Debug)]
pub struct LocalHub {
    options: LocalHubOptions,
    start_lock: tokio::sync::Mutex<()>,
    child: Mutex<Option<Child>>,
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
        }
    }

    pub async fn status(&self) -> LocalHubStatus {
        let _ = self.reap_exited();
        let Ok(dir) = self.data_dir() else {
            return LocalHubStatus {
                supported: true,
                running: false,
                pairing_code: None,
            };
        };
        let running = proc::is_ready(&dir).await;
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
        let _guard = self.start_lock.lock().await;
        let dir = self.data_dir()?;
        if proc::is_ready(&dir).await {
            return Ok(());
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| format!("无法创建数据目录: {err}"))?;

        // 若上次拉起的 Hub 正在收尾退出（如刚收到 StopHub），先等待其彻底退出；超时仍未就绪则强制终止再重启。
        if !self.need_spawn()? {
            let wait_exit_until = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < wait_exit_until {
                if proc::is_ready(&dir).await {
                    return Ok(());
                }
                if self.reap_exited()?.is_some() {
                    break;
                }
                tokio::time::sleep(POLL_STEP).await;
            }
            if !self.need_spawn()? {
                if proc::is_ready(&dir).await {
                    return Ok(());
                }
                self.stop_managed();
            }
        }

        if self.need_spawn()? {
            // 仅确认旧进程已完全退出且服务不可达时，才清理陈旧的 server.json；
            // 若等待期间外部 Hub 已就绪，则直接复用，不再重复拉起。
            if proc::is_ready(&dir).await {
                return Ok(());
            }
            let _ = tokio::fs::remove_file(dir.join("server.json")).await;
            let binary = match &self.options.server_bin {
                Some(path) => path.clone(),
                None => proc::locate_server()?,
            };
            let child = proc::launch(&binary, &dir, self.options.bind_addr.as_deref())?;
            *lock_child(&self.child)? = Some(child);
            tracing::info!(path = %binary.display(), "已启动同机 Hub");
        }

        let deadline = tokio::time::Instant::now() + READY_WAIT;
        while tokio::time::Instant::now() < deadline {
            if proc::is_ready(&dir).await {
                return Ok(());
            }
            if let Some(status) = self.reap_exited()? {
                return Err(format!("同机 Hub 启动后意外退出（{status}）"));
            }
            tokio::time::sleep(POLL_STEP).await;
        }
        if let Some(mut child) = lock_child(&self.child)?.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Err(format!("同机 Hub 未在 {} 秒内就绪", READY_WAIT.as_secs()))
    }

    /// 停止由本桌面端拉起的托管 `mesh-server` 子进程（用于升级重启前避免遗留旧版本进程）。
    pub fn stop_managed(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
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
