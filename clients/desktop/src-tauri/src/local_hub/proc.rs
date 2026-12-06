//! 同机 Hub 探活、首次配对码读取与可执行文件定位。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde::Deserialize;
use tokio::net::TcpStream;

const PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// 与 Hub 约定的首次配对码文件名（Hub 还没有任何 Link 时写入）。
const PAIRING_FILE: &str = "pairing.code";

/// Hub 写出的服务发现文件 `server.json`（这里只关心探活所需字段）。
#[derive(Debug, Deserialize)]
struct ServerFile {
    ws_url: String,
    listen_addr: String,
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

/// 服务发现文件存在且监听端口可连通，才算 Hub 正在运行。
pub(super) async fn is_ready(dir: &Path) -> bool {
    let Some(meta) = read_server(dir) else {
        return false;
    };
    probe_tcp(&tcp_target(&meta)).await
}

pub(super) fn read_pairing_code(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(PAIRING_FILE)).ok()?;
    let code = text.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

fn read_server(dir: &Path) -> Option<ServerFile> {
    let text = std::fs::read_to_string(dir.join("server.json")).ok()?;
    serde_json::from_str(&text).ok()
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
    cmd.spawn()
        .map_err(|err| format!("无法启动同机 Hub: {err}"))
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
