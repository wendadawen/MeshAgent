//! 同机 Hub 的启动与状态：探测数据目录、复用健康进程或拉起子进程，并读取首次配对码。
//!
//! 启动 Hub 是「这台机器能运行程序」的能力，不是 Link 特权；停止 Hub 与其它 Link 一样走协议指令。

mod proc;
mod stop;

use std::path::PathBuf;
use std::process::Child;
use std::sync::Mutex;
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
                self.stop_managed_async().await;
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
        self.stop_managed_async().await;
        Err(format!("同机 Hub 未在 {} 秒内就绪", READY_WAIT.as_secs()))
    }

    /// 优雅停止由本桌面端拉起的托管 `mesh-server` 子进程（Unix 先发 `SIGTERM` 等待退出，超时再升级 `SIGKILL`）。
    pub fn stop_managed(&self) {
        if let Some(mut child) = self.take_managed_child() {
            stop::terminate_child_gracefully(&mut child, GRACEFUL_STOP_TIMEOUT);
        }
    }

    /// 在阻塞线程池中优雅停止当前托管子进程，避免阻塞 Tokio 工作线程。
    async fn stop_managed_async(&self) {
        let Some(mut child) = self.take_managed_child() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || {
            stop::terminate_child_gracefully(&mut child, GRACEFUL_STOP_TIMEOUT);
        })
        .await;
    }

    /// 应用内自动更新安装/重启前优雅停止本应用包内嵌的同机 Hub：
    /// 若 `self.child` 存在则优雅停止它；若处于重启复用态（`self.child` 为 `None`），
    /// 则读取 `data_dir/server.json` 中的 `pid` 并核对可执行文件路径是否严格匹配本应用包内嵌副本，
    /// 确认匹配后才发送优雅停机信号并等待退出与端口释放，绝不误杀外部独立安装的 `mesh-server`。
    pub async fn stop_embedded_for_update(&self) {
        let _guard = self.start_lock.lock().await;
        let server_meta = match self.data_dir() {
            Ok(dir) => proc::read_server(&dir).await,
            Err(_) => None,
        };
        let target_addr = server_meta
            .as_ref()
            .map(proc::tcp_target)
            .unwrap_or_default();

        if let Some(mut child) = self.take_managed_child() {
            let already_exited = matches!(child.try_wait(), Ok(Some(_)));
            if !already_exited {
                let _ = tokio::task::spawn_blocking(move || {
                    stop::terminate_child_gracefully(&mut child, GRACEFUL_STOP_TIMEOUT);
                })
                .await;
                proc::wait_port_released(&target_addr, PORT_RELEASE_WAIT).await;
                return;
            }
        }

        let Some(embedded_bin) = self.embedded_server_bin() else {
            return;
        };
        let Some(pid) = server_meta.and_then(|meta| meta.pid) else {
            return;
        };
        if pid <= 1 || pid == std::process::id() {
            return;
        }

        let verify_bin = embedded_bin.clone();
        let matched =
            tokio::task::spawn_blocking(move || stop::process_matches_executable(pid, &verify_bin))
                .await
                .unwrap_or(false);
        if !matched {
            tracing::info!(
                pid,
                "升级检测到运行中的同机 Hub 并非本应用包内嵌副本，保持外部进程运行"
            );
            return;
        }

        tracing::info!(
            pid,
            path = %embedded_bin.display(),
            "升级前优雅停止复用态内嵌同机 Hub"
        );
        let _ = tokio::task::spawn_blocking(move || {
            stop::terminate_pid_gracefully(pid, &embedded_bin, GRACEFUL_STOP_TIMEOUT);
        })
        .await;
        proc::wait_port_released(&target_addr, PORT_RELEASE_WAIT).await;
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

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::time::Duration;

    use super::{LocalHub, LocalHubOptions, lock_child, stop};

    fn spawn_sh_trap(script: &str, marker: Option<&Path>) -> Result<(Child, ChildStdin), String> {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script, "_"]);
        if let Some(path) = marker {
            cmd.arg(path);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| err.to_string())?;
        let stdin = child.stdin.take().ok_or("缺少子进程标准输入")?;
        let mut stdout = child.stdout.take().ok_or("缺少子进程标准输出")?;
        let mut ready = [0_u8; 5];
        stdout
            .read_exact(&mut ready)
            .map_err(|err| err.to_string())?;
        assert_eq!(&ready, b"ready");
        Ok((child, stdin))
    }

    #[test]
    fn stop_managed_sends_sigterm_before_sigkill() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let marker = dir.path().join("term.flag");
        let (child, _stdin) = spawn_sh_trap(
            r#"trap 'printf term > "$1"; exit 0' TERM; printf ready; read _"#,
            Some(&marker),
        )?;
        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            bind_addr: None,
            server_bin: None,
        });
        *lock_child(&hub.child)? = Some(child);

        hub.stop_managed();

        assert_eq!(
            std::fs::read_to_string(&marker).map_err(|err| err.to_string())?,
            "term"
        );
        assert!(lock_child(&hub.child)?.is_none());
        Ok(())
    }

    #[test]
    fn terminate_child_escalates_to_sigkill_after_timeout() -> Result<(), String> {
        let (mut child, _stdin) = spawn_sh_trap(r#"trap '' TERM; printf ready; read _"#, None)?;
        stop::terminate_child_gracefully(&mut child, Duration::from_millis(120));
        assert!(matches!(child.try_wait(), Ok(Some(_))));
        Ok(())
    }

    struct TestChildGuard(Option<Child>);

    impl Drop for TestChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[tokio::test]
    async fn stop_embedded_for_update_stops_only_matching_reused_executable() -> Result<(), String>
    {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let marker = dir.path().join("reused-term.flag");
        let other_bin = dir.path().join("other-mesh-server");
        std::fs::write(&other_bin, b"other").map_err(|err| err.to_string())?;

        let (child, _stdin) = spawn_sh_trap(
            r#"trap 'printf term > "$1"; exit 0' TERM; printf ready; read _"#,
            Some(&marker),
        )?;
        let pid = child.id();
        let mut child_guard = TestChildGuard(Some(child));
        let server_json = serde_json::json!({
            "ws_url": "ws://127.0.0.1:1/ws",
            "listen_addr": "127.0.0.1:1",
            "pid": pid,
        });
        std::fs::write(
            dir.path().join("server.json"),
            serde_json::to_string(&server_json).map_err(|err| err.to_string())?,
        )
        .map_err(|err| err.to_string())?;

        // 1. 内嵌路径不匹配时，绝不停止外部进程。
        let mismatched = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            bind_addr: None,
            server_bin: Some(other_bin),
        });
        mismatched.stop_embedded_for_update().await;
        if let Some(proc_child) = child_guard.0.as_mut() {
            assert!(matches!(proc_child.try_wait(), Ok(None)));
        }
        assert!(!marker.exists());

        // 2. 内嵌路径严格匹配时，优雅发 SIGTERM 停止复用态进程。
        let matched = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(dir.path().to_path_buf()),
            bind_addr: None,
            server_bin: Some(PathBuf::from("/bin/sh")),
        });
        matched.stop_embedded_for_update().await;

        let mut proc_child = child_guard.0.take().ok_or("缺少测试子进程句柄")?;
        let status = proc_child.wait().map_err(|err| err.to_string())?;
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).map_err(|err| err.to_string())?,
            "term"
        );
        Ok(())
    }
}
