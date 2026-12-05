//! 桌面端本机 `mesh-server` 启停：探测数据目录、复用健康进程或拉起子进程。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;

use crate::HostTargetDto;

const READY_WAIT: Duration = Duration::from_secs(5);
const READY_STEP: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// 本机后台状态返回给前端的结构。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDaemonStatus {
    pub supported: bool,
    pub running: bool,
    pub ws_url: Option<String>,
    pub node_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ServerFile {
    ws_url: String,
    listen_addr: String,
    node_id: String,
    node_name: String,
    pid: u32,
}

struct Ready {
    meta: ServerFile,
    token: Option<String>,
}

#[derive(Debug)]
struct Slot {
    child: Option<Child>,
}

/// 本机守护进程管理器。
#[derive(Debug)]
pub struct LocalDaemonManager {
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
        Self {
            start_lock: tokio::sync::Mutex::new(()),
            slot: Mutex::new(Slot { child: None }),
        }
    }

    pub async fn status(&self) -> LocalDaemonStatus {
        let Ok(dir) = data_dir() else {
            return stopped();
        };
        match read_ready(&dir).await {
            Some(ready) => {
                let node_name = display_name(&ready.meta);
                LocalDaemonStatus {
                    supported: true,
                    running: true,
                    ws_url: Some(ready.meta.ws_url),
                    node_name: Some(node_name),
                }
            }
            None => stopped(),
        }
    }

    pub async fn start(&self) -> Result<HostTargetDto, String> {
        let _guard = self.start_lock.lock().await;
        let dir = data_dir()?;
        if let Some(ready) = read_ready(&dir).await {
            let Some(token) = ready.token else {
                return Err("本机后台已在运行，但缺少令牌".into());
            };
            return Ok(target_from(&ready.meta, token));
        }

        std::fs::create_dir_all(&dir).map_err(|err| format!("无法创建数据目录: {err}"))?;
        if self.need_spawn()? {
            let binary = locate_server()?;
            let child = launch(&binary, &dir)?;
            self.store_child(child)?;
            tracing::info!(path = %binary.display(), "已拉起本机后台");
        }

        let deadline = tokio::time::Instant::now() + READY_WAIT;
        loop {
            if let Some(ready) = read_ready(&dir).await
                && let Some(token) = ready.token
            {
                return Ok(target_from(&ready.meta, token));
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(READY_STEP).await;
        }

        self.kill_owned().await;
        Err("本机后台未在 5 秒内就绪".into())
    }

    pub async fn stop(&self) -> Result<(), String> {
        let _guard = self.start_lock.lock().await;
        if let Some(child) = self.take_child()? {
            terminate_child(child).await;
            tracing::info!("已停止本进程拉起的后台");
            return Ok(());
        }
        if let Ok(dir) = data_dir()
            && let Some(meta) = read_server(&dir)
            && meta.pid > 1
        {
            signal_term(meta.pid).await;
            tracing::info!(pid = meta.pid, "已向已有后台发送停止信号");
        }
        Ok(())
    }

    fn need_spawn(&self) -> Result<bool, String> {
        let mut slot = lock_slot(&self.slot)?;
        reap_finished(&mut slot.child);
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
            terminate_child(child).await;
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

fn data_dir() -> Result<PathBuf, String> {
    if let Some(custom) = std::env::var_os("MESHAGENT_HOME")
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let home = std::env::var_os("HOME").ok_or("未找到 HOME，无法定位数据目录")?;
    Ok(PathBuf::from(home).join(".meshagent"))
}

fn lock_slot(slot: &Mutex<Slot>) -> Result<std::sync::MutexGuard<'_, Slot>, String> {
    slot.lock().map_err(|_| "本机后台状态锁异常".to_string())
}

fn reap_finished(child: &mut Option<Child>) {
    let finished = match child.as_mut() {
        Some(proc) => !matches!(proc.try_wait(), Ok(None)),
        None => false,
    };
    if finished {
        *child = None;
    }
}

async fn read_ready(dir: &Path) -> Option<Ready> {
    let meta = read_server(dir)?;
    if !probe_tcp(&tcp_target(&meta)).await {
        return None;
    }
    Some(Ready {
        token: read_token(dir),
        meta,
    })
}

fn read_server(dir: &Path) -> Option<ServerFile> {
    let text = std::fs::read_to_string(dir.join("server.json")).ok()?;
    serde_json::from_str(&text).ok()
}

fn read_token(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("local.token")).ok()?;
    let token = text.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn display_name(meta: &ServerFile) -> String {
    if meta.node_name.trim().is_empty() {
        meta.node_id.clone()
    } else {
        meta.node_name.clone()
    }
}

fn target_from(meta: &ServerFile, token: String) -> HostTargetDto {
    HostTargetDto {
        host_id: "local".into(),
        name: display_name(meta),
        lan_urls: vec![meta.ws_url.clone()],
        relay_url: None,
        token: Some(token),
    }
}

fn tcp_target(meta: &ServerFile) -> String {
    let source = if meta.listen_addr.trim().is_empty() {
        websocket_host(&meta.ws_url).unwrap_or_default()
    } else {
        meta.listen_addr.trim().to_string()
    };
    normalize_listen_addr(&source)
}

fn websocket_host(ws_url: &str) -> Option<String> {
    let rest = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))?;
    let host = rest.split('/').next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

fn normalize_listen_addr(listen_addr: &str) -> String {
    if let Some(port) = listen_addr.strip_prefix("0.0.0.0:") {
        return format!("127.0.0.1:{port}");
    }
    if let Some(port) = listen_addr.strip_prefix("*:") {
        return format!("127.0.0.1:{port}");
    }
    if let Some(port) = listen_addr.strip_prefix("[::]:") {
        return format!("[::1]:{port}");
    }
    listen_addr.to_string()
}

async fn probe_tcp(addr: &str) -> bool {
    if addr.is_empty() {
        return false;
    }
    let connect = TcpStream::connect(addr);
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, connect).await,
        Ok(Ok(_))
    )
}

fn locate_server() -> Result<PathBuf, String> {
    if let Some(path) = beside_current_exe() {
        return Ok(path);
    }
    if let Some(path) = cargo_debug_binary() {
        return Ok(path);
    }
    if let Some(path) = path_binary() {
        return Ok(path);
    }
    Err("未找到 mesh-server，可把它放到程序同目录或 PATH".into())
}

fn beside_current_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join(server_file_name());
    path.is_file().then_some(path)
}

fn cargo_debug_binary() -> Option<PathBuf> {
    let root = std::env::var_os("CARGO_TARGET_DIR")?;
    let path = PathBuf::from(root).join("debug").join(server_file_name());
    path.is_file().then_some(path)
}

fn path_binary() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let path = dir.join(server_file_name());
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn server_file_name() -> &'static str {
    if cfg!(windows) {
        "mesh-server.exe"
    } else {
        "mesh-server"
    }
}

fn launch(binary: &Path, data_dir: &Path) -> Result<Child, String> {
    let (stdout, stderr) = match open_server_log(data_dir) {
        Some(file) => {
            let err = file
                .try_clone()
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            (Stdio::from(file), err)
        }
        None => (Stdio::null(), Stdio::null()),
    };
    Command::new(binary)
        .env("MESHAGENT_HOME", data_dir)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|err| format!("无法启动本机后台: {err}"))
}

fn open_server_log(data_dir: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("server.log"))
        .ok()
}

async fn terminate_child(mut child: Child) {
    signal_term(child.id()).await;
    for _ in 0..15 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => tokio::time::sleep(READY_STEP).await,
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

async fn signal_term(pid: u32) {
    if pid <= 1 {
        return;
    }
    let pid = pid.to_string();
    let joined =
        tokio::task::spawn_blocking(move || Command::new("kill").args(["-TERM", &pid]).status())
            .await;
    if let Ok(status) = joined {
        let _ = status;
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_listen_addr;

    #[test]
    fn maps_wildcard_addresses_to_loopback() {
        assert_eq!(normalize_listen_addr("0.0.0.0:9"), "127.0.0.1:9");
        assert_eq!(normalize_listen_addr("[::]:9"), "[::1]:9");
        assert_eq!(normalize_listen_addr("127.0.0.1:9"), "127.0.0.1:9");
    }
}
