//! 同机 Hub 探活、首次配对码读取与可执行文件定位。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde::Deserialize;
use tokio::net::TcpStream;

const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const PORT_POLL_STEP: Duration = Duration::from_millis(50);
/// 与 Hub 约定的首次配对码文件名（Hub 还没有任何 Link 时写入）。
const PAIRING_FILE: &str = "pairing.code";

/// Hub 写出的服务发现文件 `server.json`（包含探活地址与必填进程号）。
#[derive(Debug, Deserialize)]
pub(super) struct ServerFile {
    ws_url: String,
    listen_addr: String,
    pub(super) pid: u32,
}

pub(super) fn default_data_dir() -> Result<PathBuf, String> {
    if let Some(custom) = std::env::var_os("MESHAGENT_HOME")
        && !custom.is_empty()
    {
        return Ok(PathBuf::from(custom));
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(mesh_protocol::DEFAULT_HUB_SUBDIR));
    }
    if let Some(home) = std::env::var_os("USERPROFILE")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(mesh_protocol::DEFAULT_HUB_SUBDIR));
    }
    Err("未找到 HOME 或 USERPROFILE，无法定位数据目录".into())
}

/// 核验记录的 PID 是否仍存活且确为本进程托管子进程或目标 `mesh-server`。
pub(super) async fn is_server_pid_valid(
    pid: u32,
    expected_server_bin: Option<&Path>,
    managed_pid: Option<u32>,
) -> bool {
    let expected = expected_server_bin.map(Path::to_path_buf);
    let is_managed = managed_pid == Some(pid);
    tokio::task::spawn_blocking(move || {
        super::stop::is_pid_alive(pid)
            && (is_managed
                || super::stop::process_matches_server(
                    pid,
                    expected.as_deref(),
                    server_file_name(),
                ))
    })
    .await
    .unwrap_or(false)
}

/// 服务发现文件存在、记录的 PID 仍存活且确为本进程托管子进程或目标 `mesh-server`、并且监听端口可连通，才算 Hub 正在运行。
pub(super) async fn is_ready(
    dir: &Path,
    expected_server_bin: Option<&Path>,
    managed_pid: Option<u32>,
) -> bool {
    let Some(meta) = read_server(dir).await else {
        return false;
    };
    if !is_server_pid_valid(meta.pid, expected_server_bin, managed_pid).await {
        return false;
    }
    probe_tcp(&tcp_target(&meta)).await
}

pub(super) async fn read_pairing_code(dir: &Path) -> Option<String> {
    let text = tokio::fs::read_to_string(dir.join(PAIRING_FILE))
        .await
        .ok()?;
    let code = text.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

pub(super) async fn read_server(dir: &Path) -> Option<ServerFile> {
    let text = tokio::fs::read_to_string(dir.join("server.json"))
        .await
        .ok()?;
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
    app_version: Option<&str>,
) -> Result<Child, String> {
    // mesh-server 自身负责写入并按上限轮转 server.log，父进程不重复打开重定向，避免双写与轮转后 inode 泄漏。
    let mut cmd = Command::new(binary);
    cmd.env("MESHAGENT_HOME", data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(super::stop::CREATE_NO_WINDOW);
    if let Some(version) = app_version.map(str::trim).filter(|v| !v.is_empty()) {
        cmd.env("MESHAGENT_APP_VERSION", version);
    }
    if let Some(addr) = bind_addr {
        cmd.args(["--bind", addr]);
    }
    cmd.spawn()
        .map_err(|err| format!("无法启动同机 Hub: {err}"))
}

pub(super) fn tcp_target(meta: &ServerFile) -> String {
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

/// 等待目标监听端口停止接受连接（确保更新或重启后新版 `mesh-server` 可顺利绑定同一端口）。
/// 返回 `true` 表示端口已释放，`false` 表示超时仍被占用。
pub(super) async fn wait_port_released(addr: &str, timeout: Duration) -> bool {
    if addr.is_empty() {
        return true;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !probe_tcp(addr).await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(PORT_POLL_STEP).await;
    }
}

pub(super) fn beside_current_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join(server_file_name());
    path.is_file().then_some(path)
}

fn cargo_debug_binary() -> Option<PathBuf> {
    let root = std::env::var_os("CARGO_TARGET_DIR")?;
    let path = PathBuf::from(root).join("debug").join(server_file_name());
    path.is_file().then_some(path)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn path_binary() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let path = dir.join(server_file_name());
        if is_executable_file(&path) {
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

#[cfg(test)]
mod tests {
    use super::{ServerFile, normalize_listen_addr};

    #[test]
    fn maps_wildcard_addresses_to_loopback() {
        assert_eq!(normalize_listen_addr("0.0.0.0:9"), "127.0.0.1:9");
        assert_eq!(normalize_listen_addr("[::]:9"), "[::1]:9");
        assert_eq!(normalize_listen_addr("127.0.0.1:9"), "127.0.0.1:9");
    }

    #[test]
    fn server_file_requires_pid() -> Result<(), String> {
        let without_pid = serde_json::from_str::<ServerFile>(
            r#"{"ws_url":"ws://127.0.0.1:9/ws","listen_addr":"127.0.0.1:9"}"#,
        );
        assert!(without_pid.is_err());

        let with_pid: ServerFile = serde_json::from_str(
            r#"{"ws_url":"ws://127.0.0.1:9/ws","listen_addr":"127.0.0.1:9","pid":4242}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(with_pid.pid, 4242);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn executable_check_requires_execute_bit_on_unix() -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let plain = dir.path().join("plain-mesh-server");
        std::fs::write(&plain, b"#!/bin/sh\n").map_err(|e| e.to_string())?;
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(!super::is_executable_file(&plain));
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(super::is_executable_file(&plain));
        Ok(())
    }

    #[tokio::test]
    async fn is_ready_rejects_stale_and_unrelated_alive_pid_and_waits_port_release()
    -> Result<(), String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let server_json = dir.path().join("server.json");

        // 1. 模拟崩溃残留 server.json 且端口被无关服务占用（PID 不存在）-> 绝不误判为 running。
        let stale =
            format!(r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":99999999}}"#);
        std::fs::write(&server_json, stale).map_err(|e| e.to_string())?;
        assert!(!super::is_ready(dir.path(), None, None).await);

        // 2. PID 存活且端口可连，但进程可执行文件不是 mesh-server（复用假 PID）-> 必须拒绝。
        let alive = format!(
            r#"{{"ws_url":"ws://{addr}/ws","listen_addr":"{addr}","pid":{}}}"#,
            std::process::id()
        );
        std::fs::write(&server_json, alive).map_err(|e| e.to_string())?;
        assert!(!super::is_ready(dir.path(), None, None).await);

        // 3. 存活 PID 且可执行路径与目标二进制一致 + 端口可连 -> 判定就绪；或属于本进程直接托管的存活子进程 PID -> 判定就绪。
        let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
        assert!(super::is_ready(dir.path(), Some(&current_exe), None).await);
        assert!(super::is_ready(dir.path(), None, Some(std::process::id())).await);

        // 4. 端口持续占用时 wait_port_released 超时返回 false，释放后返回 true。
        let addr_str = addr.to_string();
        assert!(
            !super::wait_port_released(&addr_str, std::time::Duration::from_millis(80)).await,
            "端口仍被监听时必须返回 false"
        );
        drop(listener);
        assert!(
            super::wait_port_released(&addr_str, std::time::Duration::from_secs(1)).await,
            "监听释放后应返回 true"
        );
        Ok(())
    }
}
