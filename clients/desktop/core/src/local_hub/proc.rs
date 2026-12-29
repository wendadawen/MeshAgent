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
const MAX_PAIRING_CODE_BYTES: u64 = 1024;
const MAX_SERVER_JSON_BYTES: u64 = 64 * 1024;
const MAX_ACTIVITY_JSON_BYTES: u64 = 8 * 1024;
const ACTIVITY_REL_PATH: &str = "runtime/activity.json";

/// `server.json` 读取状态，区分「文件缺失」与「损坏/超限/非法软链」，避免误杀健康托管 Hub。
#[derive(Debug)]
pub(super) enum ServerRead {
    Missing,
    Corrupt,
    Ready(ServerFile),
}

/// Hub 写出的服务发现文件 `server.json`（包含探活地址、进程号、版本号、协议版本与内嵌归属）。
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ServerFile {
    ws_url: String,
    listen_addr: String,
    #[serde(default)]
    pub(super) node_id: Option<String>,
    #[serde(default)]
    pub(super) node_name: Option<String>,
    #[serde(default)]
    pub(super) pub_key: Option<String>,
    pub(super) pid: u32,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) protocol_version: Option<u16>,
    #[serde(default)]
    pub(super) embedded: bool,
}

/// 同机 Hub 实时活跃负载快照（读取自 `runtime/activity.json`）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct HubActivity {
    pub(super) active_sessions: usize,
    pub(super) active_bg_tasks: usize,
}

#[derive(Debug, Deserialize)]
struct ActivityFileDto {
    pid: u32,
    #[serde(default)]
    active_sessions: usize,
    #[serde(default)]
    active_bg_tasks: usize,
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

/// 服务发现文件存在、记录的 PID 仍存活且确为目标 `mesh-server`、并且监听端口可连通时，返回完整元信息。
pub(super) async fn read_ready_server(
    dir: &Path,
    expected_server_bin: Option<&Path>,
    managed_pid: Option<u32>,
) -> Option<ServerFile> {
    let meta = read_server(dir).await?;
    if !is_server_pid_valid(meta.pid, expected_server_bin, managed_pid).await {
        return None;
    }
    probe_tcp(&tcp_target(&meta)).await.then_some(meta)
}

/// 服务发现文件存在、记录的 PID 仍存活且确为本进程托管子进程或目标 `mesh-server`、并且监听端口可连通，才算 Hub 正在运行。
pub(super) async fn is_ready(
    dir: &Path,
    expected_server_bin: Option<&Path>,
    managed_pid: Option<u32>,
) -> bool {
    read_ready_server(dir, expected_server_bin, managed_pid)
        .await
        .is_some()
}

/// 读取并核验属于指定 PID 的 `runtime/activity.json`（缺失、损坏、软链或 PID 失配时返回 `None`，由调用方保守处理）。
pub(super) async fn read_activity(dir: &Path, expected_pid: u32) -> Option<HubActivity> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if dir_is_symlink(&dir) {
            return None;
        }
        let runtime_dir = dir.join("runtime");
        if dir_is_symlink(&runtime_dir) {
            return None;
        }
        let text =
            read_regular_file_capped(&dir.join(ACTIVITY_REL_PATH), MAX_ACTIVITY_JSON_BYTES).ok()?;
        let dto = serde_json::from_str::<ActivityFileDto>(&text).ok()?;
        if dto.pid != expected_pid {
            return None;
        }
        Some(HubActivity {
            active_sessions: dto.active_sessions,
            active_bg_tasks: dto.active_bg_tasks,
        })
    })
    .await
    .ok()
    .flatten()
}

fn invalid_data(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, err)
}

pub(super) fn read_regular_file_capped(
    path: &Path,
    max_bytes: u64,
) -> Result<String, std::io::Error> {
    use std::io::Read;
    let link_meta = std::fs::symlink_metadata(path)?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return Err(invalid_data("目标不是普通文件"));
    }
    if link_meta.len() > max_bytes {
        return Err(invalid_data("文件超出大小上限"));
    }
    let file = std::fs::File::open(path)?;
    let open_meta = file.metadata()?;
    if !open_meta.file_type().is_file() || open_meta.len() > max_bytes {
        return Err(invalid_data("文件状态异常或超出大小上限"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if link_meta.dev() != open_meta.dev() || link_meta.ino() != open_meta.ino() {
            return Err(invalid_data("文件在打开期间被替换"));
        }
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(invalid_data("文件超出大小上限"));
    }
    String::from_utf8(buf).map_err(invalid_data)
}

pub(super) fn dir_is_symlink(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink())
}

pub(super) async fn read_pairing_code(dir: &Path) -> Option<String> {
    let dir = dir.to_path_buf();
    let text = tokio::task::spawn_blocking(move || {
        if dir_is_symlink(&dir) {
            return None;
        }
        read_regular_file_capped(&dir.join(PAIRING_FILE), MAX_PAIRING_CODE_BYTES).ok()
    })
    .await
    .ok()
    .flatten()?;
    let code = text.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

pub(super) async fn read_server_state(dir: &Path) -> ServerRead {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if dir_is_symlink(&dir) {
            return ServerRead::Corrupt;
        }
        let text = match read_regular_file_capped(&dir.join("server.json"), MAX_SERVER_JSON_BYTES) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ServerRead::Missing,
            Err(_) => return ServerRead::Corrupt,
        };
        match serde_json::from_str::<ServerFile>(&text) {
            Ok(meta) => ServerRead::Ready(meta),
            Err(_) => ServerRead::Corrupt,
        }
    })
    .await
    .unwrap_or(ServerRead::Missing)
}

pub(super) async fn read_server(dir: &Path) -> Option<ServerFile> {
    match read_server_state(dir).await {
        ServerRead::Ready(meta) => Some(meta),
        ServerRead::Missing | ServerRead::Corrupt => None,
    }
}

pub(super) fn locate_server() -> Result<PathBuf, String> {
    if let Some(path) = beside_current_exe() {
        return Ok(path);
    }
    #[cfg(debug_assertions)]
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
        .env("MESHAGENT_EMBEDDED_HUB", "1")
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
    let url = ws_url.trim();
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    if !scheme.eq_ignore_ascii_case("ws") && !scheme.eq_ignore_ascii_case("wss") {
        return None;
    }
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, hp)| hp)
        .trim();
    (!host.is_empty()).then(|| host.to_string())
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
    is_executable_file(&path).then_some(path)
}

#[cfg(any(debug_assertions, test))]
fn cargo_debug_binary_in(target_dir: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let root = target_dir.filter(|v| !v.is_empty())?;
    let root_path = Path::new(root);
    if !root_path.is_absolute()
        || crate::commands::is_windows_unc_or_device_path(&root_path.to_string_lossy())
    {
        return None;
    }
    let path = root_path.join("debug").join(server_file_name());
    is_executable_file(&path).then_some(path)
}

#[cfg(debug_assertions)]
fn cargo_debug_binary() -> Option<PathBuf> {
    cargo_debug_binary_in(std::env::var_os("CARGO_TARGET_DIR").as_deref())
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

fn path_binary_in(paths: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let paths = paths?;
    for dir in std::env::split_paths(paths) {
        if !dir.is_absolute()
            || crate::commands::is_windows_unc_or_device_path(&dir.to_string_lossy())
        {
            continue;
        }
        let path = dir.join(server_file_name());
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    None
}

fn path_binary() -> Option<PathBuf> {
    path_binary_in(std::env::var_os("PATH").as_deref())
}

pub(super) fn server_file_name() -> &'static str {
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
    fn websocket_host_handles_case_query_fragment_and_userinfo() {
        assert_eq!(
            super::websocket_host("WS://127.0.0.1:8080/ws"),
            Some("127.0.0.1:8080".into())
        );
        assert_eq!(
            super::websocket_host("WSS://user:pass@127.0.0.1:8443?token=abc#frag"),
            Some("127.0.0.1:8443".into())
        );
        assert_eq!(
            super::websocket_host("ws://127.0.0.1:9000#onlyfrag"),
            Some("127.0.0.1:9000".into())
        );
        assert_eq!(
            super::websocket_host("ws://[::1]:9000?a=1"),
            Some("[::1]:9000".into())
        );
        assert_eq!(super::websocket_host("ws://user@"), None);
        assert_eq!(super::websocket_host("http://127.0.0.1:80"), None);
    }

    #[tokio::test]
    async fn read_pairing_code_and_server_reject_symlinks_and_oversized_files() -> Result<(), String>
    {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let outside = tempfile::tempdir().map_err(|e| e.to_string())?;
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "TOPSECRET").map_err(|e| e.to_string())?;

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, dir.path().join(super::PAIRING_FILE))
                .map_err(|e| e.to_string())?;
            assert_eq!(super::read_pairing_code(dir.path()).await, None);
            std::fs::remove_file(dir.path().join(super::PAIRING_FILE))
                .map_err(|e| e.to_string())?;

            std::os::unix::fs::symlink(&secret, dir.path().join("server.json"))
                .map_err(|e| e.to_string())?;
            assert!(matches!(
                super::read_server_state(dir.path()).await,
                super::ServerRead::Corrupt
            ));
            std::fs::remove_file(dir.path().join("server.json")).map_err(|e| e.to_string())?;
        }

        // 超大 pairing.code 与 server.json 必须拒绝读取。
        let huge_code = "A".repeat(super::MAX_PAIRING_CODE_BYTES as usize + 10);
        std::fs::write(dir.path().join(super::PAIRING_FILE), huge_code)
            .map_err(|e| e.to_string())?;
        assert_eq!(super::read_pairing_code(dir.path()).await, None);

        std::fs::write(dir.path().join(super::PAIRING_FILE), " 123456 \n")
            .map_err(|e| e.to_string())?;
        assert_eq!(
            super::read_pairing_code(dir.path()).await,
            Some("123456".into())
        );

        let huge_json = format!(
            r#"{{"ws_url":"ws://127.0.0.1:1/ws","listen_addr":"127.0.0.1:1","pid":1,"pad":"{}"}}"#,
            "x".repeat(super::MAX_SERVER_JSON_BYTES as usize + 10)
        );
        std::fs::write(dir.path().join("server.json"), huge_json).map_err(|e| e.to_string())?;
        assert!(matches!(
            super::read_server_state(dir.path()).await,
            super::ServerRead::Corrupt
        ));

        std::fs::write(dir.path().join("server.json"), "{broken").map_err(|e| e.to_string())?;
        assert!(matches!(
            super::read_server_state(dir.path()).await,
            super::ServerRead::Corrupt
        ));
        Ok(())
    }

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
        // path_binary_in 必须忽略空项与相对路径，仅命中绝对路径目录。
        let bin = dir.path().join(super::server_file_name());
        std::fs::write(&bin, b"#!/bin/sh\n").map_err(|e| e.to_string())?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        let bad = std::env::join_paths([
            std::path::Path::new(""),
            std::path::Path::new("rel/bin"),
            std::path::Path::new(r"\\server\share\bin"),
        ])
        .map_err(|e| e.to_string())?;
        assert_eq!(super::path_binary_in(Some(bad.as_os_str())), None);
        let good = std::env::join_paths([std::path::Path::new("rel/bin"), dir.path()])
            .map_err(|e| e.to_string())?;
        assert_eq!(super::path_binary_in(Some(good.as_os_str())), Some(bin));
        for bad_target in ["", "rel/target", r"\\server\target"] {
            assert_eq!(
                super::cargo_debug_binary_in(Some(std::ffi::OsStr::new(bad_target))),
                None
            );
        }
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
