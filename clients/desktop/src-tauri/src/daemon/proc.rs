//! 守护进程探活、可执行文件定位与子进程收尾工具。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpStream;

use crate::HostTargetDto;

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const TERM_STEP: Duration = Duration::from_millis(100);

#[derive(Debug, Deserialize)]
pub(super) struct ServerFile {
    pub ws_url: String,
    pub listen_addr: String,
    pub node_id: String,
    pub node_name: String,
    pub pid: u32,
}

pub(super) struct Ready {
    pub meta: ServerFile,
    pub token: Option<String>,
}

pub(super) fn default_data_dir() -> Result<PathBuf, String> {
    if let Some(custom) = std::env::var_os("MESHAGENT_HOME")
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    let home = std::env::var_os("HOME").ok_or("未找到 HOME，无法定位数据目录")?;
    Ok(PathBuf::from(home).join(".meshagent"))
}

pub(super) fn reap_finished(child: &mut Option<Child>) {
    let finished = match child.as_mut() {
        Some(proc) => !matches!(proc.try_wait(), Ok(None)),
        None => false,
    };
    if finished {
        *child = None;
    }
}

pub(super) async fn read_ready(dir: &Path) -> Option<Ready> {
    let meta = read_server(dir)?;
    if !probe_tcp(&tcp_target(&meta)).await {
        return None;
    }
    Some(Ready {
        token: read_token(dir),
        meta,
    })
}

pub(super) fn read_server(dir: &Path) -> Option<ServerFile> {
    let text = std::fs::read_to_string(dir.join("server.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub(super) fn display_name(meta: &ServerFile) -> String {
    if meta.node_name.trim().is_empty() {
        meta.node_id.clone()
    } else {
        meta.node_name.clone()
    }
}

pub(super) fn target_from(meta: &ServerFile, token: String) -> HostTargetDto {
    HostTargetDto {
        host_id: "local".into(),
        name: display_name(meta),
        lan_urls: vec![meta.ws_url.clone()],
        relay_url: None,
        token: Some(token),
    }
}

pub(super) fn locate_server() -> Result<PathBuf, String> {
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

pub(super) fn launch(
    binary: &Path,
    data_dir: &Path,
    bind_addr: Option<&str>,
) -> Result<Child, String> {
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
    let mut cmd = Command::new(binary);
    cmd.env("MESHAGENT_HOME", data_dir)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    if let Some(addr) = bind_addr {
        cmd.args(["--bind", addr]);
    }
    cmd.spawn().map_err(|err| format!("无法启动本机后台: {err}"))
}

pub(super) async fn terminate_child(mut child: Child) {
    signal_term(child.id()).await;
    for _ in 0..20 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => tokio::time::sleep(TERM_STEP).await,
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) async fn signal_term(pid: u32) {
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

fn read_token(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("local.token")).ok()?;
    let token = text.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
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

fn open_server_log(data_dir: &Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("server.log"))
        .ok()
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
