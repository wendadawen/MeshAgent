//! 桌面端本机 `mesh-server` 启停：探测数据目录、复用健康进程或拉起子进程。

mod proc;

use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

use crate::HostTargetDto;

const READY_WAIT: Duration = Duration::from_secs(5);
const STOP_WAIT: Duration = Duration::from_secs(2);
const POLL_STEP: Duration = Duration::from_millis(50);

/// 本机后台状态返回给前端的结构。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDaemonStatus {
    pub supported: bool,
    pub running: bool,
    pub ws_url: Option<String>,
    pub node_name: Option<String>,
}

/// 守护进程启动选项（生产环境走默认环境变量与端口，集成测试可注入独立目录与随机端口）。
#[derive(Debug, Default, Clone)]
pub struct DaemonOptions {
    pub data_dir: Option<PathBuf>,
    pub bind_addr: Option<String>,
    pub server_bin: Option<PathBuf>,
}

#[derive(Debug)]
struct Slot {
    child: Option<Child>,
}

/// 本机守护进程管理器。
#[derive(Debug)]
pub struct LocalDaemonManager {
    options: DaemonOptions,
    start_lock: tokio::sync::Mutex<()>,
    slot: Mutex<Slot>,
}

impl Default for LocalDaemonManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalDaemonManager {
    pub fn new() -> Self {
        Self::with_options(DaemonOptions::default())
    }

    pub fn with_options(options: DaemonOptions) -> Self {
        Self {
            options,
            start_lock: tokio::sync::Mutex::new(()),
            slot: Mutex::new(Slot { child: None }),
        }
    }

    pub async fn status(&self) -> LocalDaemonStatus {
        let Ok(dir) = self.resolve_data_dir() else {
            return stopped();
        };
        match proc::read_ready(&dir).await {
            Some(ready) => LocalDaemonStatus {
                supported: true,
                running: true,
                ws_url: Some(ready.meta.ws_url.clone()),
                node_name: Some(proc::display_name(&ready.meta)),
            },
            None => stopped(),
        }
    }

    pub async fn start(&self) -> Result<HostTargetDto, String> {
        let _guard = self.start_lock.lock().await;
        let dir = self.resolve_data_dir()?;
        if let Some(ready) = proc::read_ready(&dir).await {
            let Some(token) = ready.token else {
                return Err("本机后台已在运行，但缺少令牌".into());
            };
            return Ok(proc::target_from(&ready.meta, token));
        }

        std::fs::create_dir_all(&dir).map_err(|err| format!("无法创建数据目录: {err}"))?;
        let _ = std::fs::remove_file(dir.join("server.json"));

        if self.need_spawn()? {
            let binary = match &self.options.server_bin {
                Some(path) => path.clone(),
                None => proc::locate_server()?,
            };
            let child = proc::launch(&binary, &dir, self.options.bind_addr.as_deref())?;
            self.store_child(child)?;
            tracing::info!(path = %binary.display(), "已拉起本机后台");
        }

        let deadline = tokio::time::Instant::now() + READY_WAIT;
        loop {
            if let Some(ready) = proc::read_ready(&dir).await
                && let Some(token) = ready.token
            {
                return Ok(proc::target_from(&ready.meta, token));
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL_STEP).await;
        }

        self.kill_owned().await;
        Err("本机后台未在 5 秒内就绪".into())
    }

    pub async fn stop(&self) -> Result<(), String> {
        let _guard = self.start_lock.lock().await;
        if let Some(child) = self.take_child()? {
            proc::terminate_child(child).await;
            tracing::info!("已停止本进程拉起的后台");
            return Ok(());
        }
        if let Ok(dir) = self.resolve_data_dir()
            && let Some(meta) = proc::read_server(&dir)
            && meta.pid > 1
        {
            proc::signal_term(meta.pid).await;
            tracing::info!(pid = meta.pid, "已向已有后台发送停止信号");
            let deadline = tokio::time::Instant::now() + STOP_WAIT;
            while tokio::time::Instant::now() < deadline {
                if proc::read_ready(&dir).await.is_none() {
                    break;
                }
                tokio::time::sleep(POLL_STEP).await;
            }
        }
        Ok(())
    }

    fn resolve_data_dir(&self) -> Result<PathBuf, String> {
        if let Some(custom) = &self.options.data_dir {
            return Ok(custom.clone());
        }
        proc::default_data_dir()
    }

    fn need_spawn(&self) -> Result<bool, String> {
        let mut slot = lock_slot(&self.slot)?;
        proc::reap_finished(&mut slot.child);
        Ok(slot.child.is_none())
    }

    fn store_child(&self, child: Child) -> Result<(), String> {
        lock_slot(&self.slot)?.child = Some(child);
        Ok(())
    }

    fn take_child(&self) -> Result<Option<Child>, String> {
        Ok(lock_slot(&self.slot)?.child.take())
    }

    async fn kill_owned(&self) {
        let taken = lock_slot(&self.slot)
            .ok()
            .and_then(|mut slot| slot.child.take());
        if let Some(child) = taken {
            proc::terminate_child(child).await;
        }
    }
}

fn stopped() -> LocalDaemonStatus {
    LocalDaemonStatus {
        supported: true,
        running: false,
        ws_url: None,
        node_name: None,
    }
}

fn lock_slot(slot: &Mutex<Slot>) -> Result<std::sync::MutexGuard<'_, Slot>, String> {
    slot.lock().map_err(|_| "本机后台状态锁异常".to_string())
}
