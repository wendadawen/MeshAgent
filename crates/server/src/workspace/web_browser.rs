//! Hub 宿主机真实浏览器自动发现与按需拉起管理（复用本机 Chrome/Chromium/Edge，零内置浏览器内核）。

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, PROBE_TIMEOUT, loopback_http_request, normalize_loopback_ws_url,
    percent_encode_query, validate_cdp_navigate_url, validate_target_id,
};

const COMMON_CDP_PORTS: &[u16] = &[9222, 9223, 9224, 9229, 9333];
const BROWSER_BOOT_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct ManagedBrowser {
    pub(super) port: u16,
    pub(super) name: String,
    child: Child,
}

impl ManagedBrowser {
    pub(super) fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) async fn shutdown(&mut self) {
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
    }
}

pub(super) struct CdpBrowserProbe {
    pub(super) name: String,
    pub(super) is_headless: bool,
    pub(super) browser_ws_url: Option<String>,
}

/// 探测指定回环端口的 CDP 版本元数据（区分无界面托管 Chrome 与用户自行打开的可见浏览器）。
pub(super) async fn probe_cdp_info(port: u16) -> Option<CdpBrowserProbe> {
    let (status, _, bytes) = loopback_http_request(
        "GET",
        "127.0.0.1",
        "127.0.0.1",
        port,
        "/json/version",
        PROBE_TIMEOUT,
    )
    .await
    .ok()?;
    if status >= 400 {
        return None;
    }
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let name = val
        .get("Browser")
        .and_then(Value::as_str)
        .unwrap_or("Chrome")
        .to_owned();
    let ua = val.get("User-Agent").and_then(Value::as_str).unwrap_or("");
    let is_headless = ua.contains("HeadlessChrome") || name.contains("HeadlessChrome");
    let browser_ws_url = val
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(CdpBrowserProbe {
        name,
        is_headless,
        browser_ws_url,
    })
}

/// 探测指定回环端口是否存在活跃 CDP 浏览器，返回其浏览器标识（如 `Chrome/135.0`）。
pub(super) async fn probe_cdp_port(port: u16) -> Option<String> {
    probe_cdp_info(port).await.map(|p| p.name)
}

/// 从 Chrome `SingletonLock` 符号链接目标（格式 `<host>-<pid>`）提取托管 Chrome 进程号。
#[cfg(unix)]
fn parse_singleton_lock_pid(target: &str) -> Option<u32> {
    let pid_str = target.rsplit('-').next()?;
    let pid: u32 = pid_str.parse().ok()?;
    (pid > 1).then_some(pid)
}

/// 优雅关闭卡死的无界面托管 Chrome：先发 CDP `Browser.close`；若因 GPU 合成器卡死无响应，
/// 则仅对 `data_dir/browser-profile/SingletonLock` 指向的自有托管进程发送 `SIGTERM`（绝不触碰用户可见 Chrome）。
pub(super) async fn close_headless_browser_gracefully(port: u16, data_dir: &Path) -> bool {
    let Some(info) = probe_cdp_info(port).await else {
        return true;
    };
    if !info.is_headless {
        return false;
    }
    if let Some(raw_ws) = info.browser_ws_url
        && let Ok(ws_url) = normalize_loopback_ws_url(&raw_ws)
        && let Ok(Ok((mut ws, _))) =
            tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::connect_async(&ws_url)).await
    {
        let close_msg = Message::Text(
            json!({ "id": 1, "method": "Browser.close", "params": {} })
                .to_string()
                .into(),
        );
        let _ = tokio::time::timeout(HTTP_TIMEOUT, ws.send(close_msg)).await;
        let _ = ws.close(None).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            if probe_cdp_port(port).await.is_none() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    #[cfg(unix)]
    {
        let lock_path = data_dir.join("browser-profile").join("SingletonLock");
        if let Ok(link) = std::fs::read_link(&lock_path)
            && let Some(pid) = link.to_str().and_then(parse_singleton_lock_pid)
        {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
            while tokio::time::Instant::now() < deadline {
                if probe_cdp_port(port).await.is_none() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = data_dir;
    probe_cdp_port(port).await.is_none()
}

/// 并发探测常用回环调试端口，优先复用用户或外部浏览器 MCP 已经打开的 Chrome。
pub(super) async fn discover_existing_cdp() -> Option<(u16, String)> {
    for &port in COMMON_CDP_PORTS {
        if let Some(name) = probe_cdp_port(port).await {
            return Some((port, name));
        }
    }
    None
}

/// 在 Hub 宿主机按需拉起持久化配置目录的 Chrome/Chromium/Edge（无界面后台运行，登录态落盘保留）。
pub(super) async fn launch_managed_browser(
    data_dir: &Path,
) -> Result<ManagedBrowser, WorkspaceError> {
    let bin = find_chrome_binary().ok_or_else(|| {
        WorkspaceError::NotFound(
            "未在 Hub 机器上找到 Chrome / Chromium / Edge，请安装 Chrome 后重试（或设置 MESHAGENT_CHROME_BIN）"
                .into(),
        )
    })?;
    let profile_dir = data_dir.join("browser-profile");
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|err| WorkspaceError::Io(format!("创建浏览器配置目录失败: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o700));
    }

    let port = pick_cdp_port()?;
    let mut child = spawn_chrome_on_port(&bin, &profile_dir, port, true)?;

    let deadline = tokio::time::Instant::now() + BROWSER_BOOT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(WorkspaceError::Io(format!(
                "宿主机浏览器启动后立即退出（状态: {status}）"
            )));
        }
        if let Some(name) = probe_cdp_port(port).await {
            return Ok(ManagedBrowser { port, name, child });
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    let _ = child.start_kill();
    Err(WorkspaceError::Io(format!(
        "等待宿主机浏览器在端口 {port} 就绪超时"
    )))
}

/// 供 `mesh-server browser-mcp` 按需确保宿主机共享 Chrome 在目标端口运行（独立托管不随单会话退出而杀掉）。
pub(super) async fn ensure_detached_browser_on_port(
    data_dir: &Path,
    port: u16,
) -> Result<(), WorkspaceError> {
    if probe_cdp_port(port).await.is_some() {
        return Ok(());
    }
    let bin = find_chrome_binary().ok_or_else(|| {
        WorkspaceError::NotFound(
            "未在 Hub 机器上找到 Chrome / Chromium / Edge，请安装 Chrome 后重试（或设置 MESHAGENT_CHROME_BIN）"
                .into(),
        )
    })?;
    let profile_dir = data_dir.join("browser-profile");
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|err| WorkspaceError::Io(format!("创建浏览器配置目录失败: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o700));
    }

    let mut child = spawn_chrome_on_port(&bin, &profile_dir, port, false)?;
    let deadline = tokio::time::Instant::now() + BROWSER_BOOT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if probe_cdp_port(port).await.is_some() {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            // 并发会话同时触发拉起时，后启动实例会因 SingletonLock 退出；宽限探测若已有实例就绪则直接放行。
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if probe_cdp_port(port).await.is_some() {
                    return Ok(());
                }
            }
            return Err(WorkspaceError::Io(format!(
                "宿主机浏览器启动后立即退出（状态: {status}）"
            )));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let _ = child.start_kill();
    Err(WorkspaceError::Io(format!(
        "等待宿主机浏览器在端口 {port} 就绪超时"
    )))
}

/// 仅用于真机集成测试：在随机空闲端口拉起独立隔离 Chrome（绝不触碰用户正在运行的 9222 浏览器）。
#[cfg(test)]
pub(super) async fn launch_isolated_test_browser(
    data_dir: &Path,
) -> Result<ManagedBrowser, WorkspaceError> {
    let bin =
        find_chrome_binary().ok_or_else(|| WorkspaceError::NotFound("未找到 Chrome".into()))?;
    let profile_dir = data_dir.join("test-profile");
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let listener =
        TcpListener::bind(("127.0.0.1", 0)).map_err(|err| WorkspaceError::Io(err.to_string()))?;
    let port = listener
        .local_addr()
        .map_err(|err| WorkspaceError::Io(err.to_string()))?
        .port();
    drop(listener);
    let mut child = spawn_chrome_on_port(&bin, &profile_dir, port, true)?;
    let deadline = tokio::time::Instant::now() + BROWSER_BOOT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Some(name) = probe_cdp_port(port).await {
            return Ok(ManagedBrowser { port, name, child });
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let _ = child.start_kill();
    Err(WorkspaceError::Io("隔离测试 Chrome 启动超时".into()))
}

fn spawn_chrome_on_port(
    bin: &Path,
    profile_dir: &Path,
    port: u16,
    kill_on_drop: bool,
) -> Result<Child, WorkspaceError> {
    let mut cmd = Command::new(bin);
    cmd.args([
        "--headless=new",
        // 避免 macOS 休眠唤醒后 headless GPU 进程崩溃导致 Page.captureScreenshot 永久 -32603 Internal error。
        "--disable-gpu",
        "--remote-debugging-address=127.0.0.1",
        &format!("--remote-debugging-port={port}"),
        &format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--force-device-scale-factor=2",
        "--window-size=1280,800",
        "about:blank",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(kill_on_drop);
    cmd.spawn()
        .map_err(|err| WorkspaceError::Io(format!("启动宿主机浏览器失败: {err}")))
}

/// 在指定 CDP 端口的浏览器中新建标签页（兼容新版 Chrome `PUT /json/new` 与旧版 `GET /json/new`）。
pub(super) async fn cdp_create_tab(port: u16, url: Option<&str>) -> Result<Value, WorkspaceError> {
    let path = match url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let safe = validate_cdp_navigate_url(raw)?;
            format!("/json/new?{}", percent_encode_query(&safe))
        }
        None => "/json/new".to_owned(),
    };
    let (status, _, bytes) =
        loopback_http_request("PUT", "127.0.0.1", "127.0.0.1", port, &path, HTTP_TIMEOUT).await?;
    let (status, bytes) = if status == 405 {
        let (s2, _, b2) =
            loopback_http_request("GET", "127.0.0.1", "127.0.0.1", port, &path, HTTP_TIMEOUT)
                .await?;
        (s2, b2)
    } else {
        (status, bytes)
    };
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "新建浏览器标签页失败（HTTP {status}）"
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| WorkspaceError::Io(format!("解析新建标签页信息失败: {err}")))
}

/// 关闭指定 CDP 端口浏览器中的目标标签页。
pub(super) async fn cdp_close_tab(port: u16, target_id: &str) -> Result<(), WorkspaceError> {
    let safe_id = validate_target_id(target_id)?;
    let path = format!("/json/close/{safe_id}");
    let (status, _, _) =
        loopback_http_request("GET", "127.0.0.1", "127.0.0.1", port, &path, HTTP_TIMEOUT).await?;
    if status >= 400 {
        return Err(WorkspaceError::Io(format!(
            "关闭浏览器标签页失败（HTTP {status}）"
        )));
    }
    Ok(())
}

pub(super) fn pick_cdp_port() -> Result<u16, WorkspaceError> {
    if TcpListener::bind(("127.0.0.1", 9222)).is_ok() {
        return Ok(9222);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| WorkspaceError::Io(format!("分配本机调试端口失败: {err}")))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|err| WorkspaceError::Io(err.to_string()))
}

fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("MESHAGENT_CHROME_BIN") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates: &[&str] = &[
        #[cfg(target_os = "macos")]
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        #[cfg(target_os = "macos")]
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        #[cfg(target_os = "macos")]
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        #[cfg(target_os = "macos")]
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        #[cfg(target_os = "linux")]
        "/usr/bin/google-chrome",
        #[cfg(target_os = "linux")]
        "/usr/bin/google-chrome-stable",
        #[cfg(target_os = "linux")]
        "/usr/bin/chromium",
        #[cfg(target_os = "linux")]
        "/usr/bin/chromium-browser",
        #[cfg(target_os = "linux")]
        "/usr/bin/microsoft-edge",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in [
                "google-chrome",
                "google-chrome-stable",
                "chromium",
                "chromium-browser",
                "microsoft-edge",
            ] {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::web::WebPreviewManager;
    use mesh_protocol::Event;
    use tokio::sync::broadcast;

    #[cfg(unix)]
    #[test]
    fn parses_singleton_lock_pid_safely() {
        assert_eq!(
            parse_singleton_lock_pid("MacBook-Pro-2.local-86584"),
            Some(86584)
        );
        assert_eq!(parse_singleton_lock_pid("host-1"), None);
        assert_eq!(parse_singleton_lock_pid("invalid"), None);
    }

    #[tokio::test]
    #[ignore = "需要本机安装 Chrome，用于真机冒烟验证"]
    async fn real_chrome_ensure_attach_receives_frame_and_shuts_down() {
        let dir = std::env::temp_dir().join(format!("mesh-chrome-smoke-{}", uuid::Uuid::new_v4()));
        let (tx, mut rx) = broadcast::channel(32);
        let mgr = WebPreviewManager::new(dir.clone(), tx);

        let t0 = std::time::Instant::now();
        let info = mgr.ensure_browser(None).await.expect("ensure_browser");
        eprintln!(
            "[smoke] ensure_browser OK in {:?}: {} on port {}, {} target(s)",
            t0.elapsed(),
            info.browser_name,
            info.port,
            info.targets.len()
        );
        let first = info.targets.first().expect("at least one tab");
        mgr.cdp_attach(
            "s1",
            "s1",
            "t1",
            &first.ws_url,
            crate::workspace::CdpViewport::from_request(1280, 800, Some(2), Some(false)),
        )
        .await
        .expect("cdp_attach");

        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let env = rx.recv().await.expect("event");
                if let Event::WebScreencastFrame {
                    image_base64,
                    width,
                    height,
                    ..
                } = env.event
                {
                    return (image_base64.len(), width, height);
                }
            }
        })
        .await
        .expect("must receive first JPEG frame within 5s");
        eprintln!(
            "[smoke] received JPEG frame in {:?}: {} base64 bytes ({}x{})",
            t0.elapsed(),
            frame.0,
            frame.1,
            frame.2
        );
        assert!(frame.0 > 100);

        let created = mgr
            .cdp_new_tab(info.port, None, None)
            .await
            .expect("new tab");
        mgr.cdp_close_tab(info.port, &created.id)
            .await
            .expect("close tab");
        mgr.shutdown_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
