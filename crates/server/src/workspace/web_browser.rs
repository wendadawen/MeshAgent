//! Hub 独占托管的隔离浏览器生命周期管理（优先使用独立 Bundle ID 的 Chrome for Testing / Chromium，零外部 9222 探测）。

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;

use crate::fs_util::ensure_real_dir;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser_lock::{
    CHROMIUM_PROFILE_IN_USE_CODE, clear_session_restore_state, has_live_profile_lock,
    reclaim_stale_profile_lock,
};
use crate::workspace::web_http::{
    HTTP_TIMEOUT, PROBE_TIMEOUT, cdp_http_request, normalize_loopback_ws_url,
    parse_cdp_navigate_url, percent_encode_query, validate_target_id,
};

const BROWSER_BOOT_TIMEOUT: Duration = Duration::from_secs(8);
const BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// 由 Hub 唯一拉起并精确持有句柄的隔离无头浏览器进程。
pub(super) struct ManagedBrowser {
    pub(super) port: u16,
    child: Child,
    /// 记录拉起时的独立进程组 ID（主 PID 退出并被 `try_wait` 回收后，`child.id()` 会变 `None`，需靠此字段清理残余子进程）。
    pgid: Option<u32>,
}

impl Drop for ManagedBrowser {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            mesh_execution::kill_process_group_now(pgid);
        }
    }
}

impl ManagedBrowser {
    #[cfg(test)]
    pub(super) fn for_test(port: u16, child: Child) -> Self {
        let pgid = child.id();
        Self { port, child, pgid }
    }

    pub(super) fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) async fn shutdown(&mut self) -> bool {
        if self.is_running() {
            request_browser_close(self.port).await;
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await,
                Ok(Ok(_))
            ) {
                mesh_execution::terminate(&mut self.child).await;
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(1), self.child.wait()).await,
                    Ok(Ok(_))
                ) {
                    return false;
                }
            }
        }
        if let Some(pgid) = self.pgid.take() {
            mesh_execution::kill_process_group_now(pgid);
        }
        true
    }
}

/// 探测指定回环端口的 CDP 浏览器级 WebSocket 调试地址。
pub(super) async fn probe_cdp_browser_ws(port: u16) -> Option<String> {
    let (status, bytes) = cdp_http_request("GET", port, "/json/version", PROBE_TIMEOUT)
        .await
        .ok()?;
    (status < 400).then_some(())?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// 探测指定回环端口是否存在活跃 CDP 浏览器。
pub(super) async fn probe_cdp_port(port: u16) -> bool {
    probe_cdp_browser_ws(port).await.is_some()
}

/// 向已确认归属的托管隔离 Chrome 发送优雅退出指令（2 秒总超时，发完 `Browser.close` 即返回，不再苦等 WS 关闭握手）。
pub(super) async fn request_browser_close(port: u16) {
    let _ = tokio::time::timeout(BROWSER_CLOSE_TIMEOUT, async {
        let Some(raw_ws) = probe_cdp_browser_ws(port).await else {
            return;
        };
        let Ok(ws_url) = normalize_loopback_ws_url(&raw_ws) else {
            return;
        };
        let Ok((mut ws, _)) = tokio_tungstenite::connect_async(&ws_url).await else {
            return;
        };
        let close = Message::Text(
            json!({ "id": 1, "method": "Browser.close", "params": {} })
                .to_string()
                .into(),
        );
        let _ = ws.send(close).await;
    })
    .await;
}

/// 在 Hub 宿主机按需拉起持久化配置目录的隔离 Chrome for Testing / Chromium（登录态落盘保留）。
pub(super) async fn launch_managed_browser(
    data_dir: &Path,
) -> Result<ManagedBrowser, WorkspaceError> {
    ensure_real_dir(data_dir, false)
        .map_err(|err| WorkspaceError::Io(format!("校验 Hub 数据目录失败: {err}")))?;
    let profile_dir = data_dir.join("browser-profile");
    ensure_real_dir(&profile_dir, true)
        .map_err(|err| WorkspaceError::Io(format!("创建浏览器配置目录失败: {err}")))?;
    launch_browser_in_profile(&profile_dir).await
}

/// 仅用于真机集成测试：在独立临时配置目录与随机端口拉起隔离无头 Chrome。
#[cfg(test)]
pub(super) async fn launch_isolated_test_browser(
    data_dir: &Path,
) -> Result<ManagedBrowser, WorkspaceError> {
    let profile_dir = data_dir.join("test-profile");
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    launch_browser_in_profile(&profile_dir).await
}

async fn launch_browser_in_profile(profile_dir: &Path) -> Result<ManagedBrowser, WorkspaceError> {
    let bin = find_chrome_binary().ok_or_else(|| {
        WorkspaceError::BrowserConnection(
            "未在 Hub 机器上找到 Chrome / Chromium / Edge，请安装 Chrome 后重试（或设置 MESHAGENT_CHROME_BIN）"
                .into(),
        )
    })?;
    if !has_live_profile_lock(profile_dir).await {
        clear_session_restore_state(profile_dir).await;
    }
    match boot_browser_once(&bin, profile_dir).await {
        Ok(browser) => Ok(browser),
        Err(BootFailure::ProfileInUse) => {
            if reclaim_stale_profile_lock(profile_dir).await {
                clear_session_restore_state(profile_dir).await;
                match boot_browser_once(&bin, profile_dir).await {
                    Ok(browser) => return Ok(browser),
                    Err(BootFailure::ProfileInUse) => {}
                    Err(BootFailure::Other(err)) => return Err(err),
                }
            }
            Err(WorkspaceError::Io(
                "宿主机隔离浏览器配置目录正被占用（exit 21），请关闭残留浏览器后重试".into(),
            ))
        }
        Err(BootFailure::Other(err)) => Err(err),
    }
}

enum BootFailure {
    ProfileInUse,
    Other(WorkspaceError),
}

async fn boot_browser_once(bin: &Path, profile_dir: &Path) -> Result<ManagedBrowser, BootFailure> {
    let port = pick_ephemeral_port().map_err(BootFailure::Other)?;
    let mut child = spawn_chrome_on_port(bin, profile_dir, port).map_err(BootFailure::Other)?;

    let deadline = tokio::time::Instant::now() + BROWSER_BOOT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            if status.code() == Some(CHROMIUM_PROFILE_IN_USE_CODE) {
                return Err(BootFailure::ProfileInUse);
            }
            return Err(BootFailure::Other(WorkspaceError::Io(format!(
                "宿主机浏览器启动后立即退出（状态: {status}）"
            ))));
        }
        if probe_cdp_port(port).await {
            let pgid = child.id();
            return Ok(ManagedBrowser { port, child, pgid });
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    mesh_execution::terminate(&mut child).await;
    Err(BootFailure::Other(WorkspaceError::Io(format!(
        "等待宿主机浏览器在端口 {port} 就绪超时"
    ))))
}

fn spawn_chrome_on_port(
    bin: &Path,
    profile_dir: &Path,
    port: u16,
) -> Result<Child, WorkspaceError> {
    let mut cmd = Command::new(bin);
    // 统一无头模式并禁用 GPU，避免弹窗抢焦点及休眠唤醒后 headless GPU 进程永久 -32603。
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--force-device-scale-factor=2",
        "--window-size=1280,800",
    ]);
    cmd.args([
        "--disable-blink-features=AutomationControlled",
        "--disable-features=OptimizationGuideModelDownloading,OptimizationHintsFetching,OptimizationTargetPrediction,OptimizationHints,MediaRouter,Translate",
        "--disable-component-update",
        "--disable-sync",
        "--metrics-recording-only",
        "--no-service-autorun",
        "--remote-debugging-address=127.0.0.1",
        &format!("--remote-debugging-port={port}"),
        &format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-session-crashed-bubble",
        "--disable-background-networking",
        "about:blank",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn()
        .map_err(|err| WorkspaceError::Io(format!("启动宿主机浏览器失败: {err}")))
}

/// 在指定 CDP 端口的浏览器中新建标签页（兼容新版 Chrome `PUT /json/new` 与旧版 `GET /json/new`）。
pub(super) async fn cdp_create_tab(
    port: u16,
    url: Option<&str>,
    blocked_loopback_ports: &[u16],
) -> Result<Value, WorkspaceError> {
    let path = match url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let safe = parse_cdp_navigate_url(raw, blocked_loopback_ports)?;
            format!("/json/new?{}", percent_encode_query(&safe))
        }
        None => "/json/new".to_owned(),
    };
    let (status, bytes) = cdp_http_request("PUT", port, &path, HTTP_TIMEOUT).await?;
    let (status, bytes) = if status == 405 {
        cdp_http_request("GET", port, &path, HTTP_TIMEOUT).await?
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

/// 关闭指定 CDP 端口浏览器中的目标标签页：404 视作已关闭，HTTP 失败时回落浏览器 WS `Target.closeTarget` 并校验 `result.success`。
pub(super) async fn cdp_close_tab(port: u16, target_id: &str) -> Result<(), WorkspaceError> {
    let safe_id = validate_target_id(target_id)?;
    let path = format!("/json/close/{safe_id}");
    if let Ok((status, _)) = cdp_http_request("GET", port, &path, HTTP_TIMEOUT).await
        && ((200..300).contains(&status) || status == 404)
    {
        return Ok(());
    }
    if let Some(raw_ws) = probe_cdp_browser_ws(port).await
        && let Ok(ws_url) = normalize_loopback_ws_url(&raw_ws)
        && let Ok(Ok((mut ws, _))) =
            tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::connect_async(&ws_url)).await
    {
        let res = crate::workspace::web_window::cdp_call_once(
            &mut ws,
            1,
            "Target.closeTarget",
            json!({ "targetId": safe_id }),
            HTTP_TIMEOUT,
        )
        .await;
        let _ = ws.close(None).await;
        if let Ok(val) = res
            && val.pointer("/result/success").and_then(Value::as_bool) == Some(true)
        {
            return Ok(());
        }
    }
    Err(WorkspaceError::Io("关闭浏览器标签页失败".into()))
}

/// 始终分配随机隔离回环端口，彻底避免与宿主机用户手动打开的 9222 浏览器冲突。
fn pick_ephemeral_port() -> Result<u16, WorkspaceError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| WorkspaceError::Io(format!("分配本机调试端口失败: {err}")))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|err| WorkspaceError::Io(err.to_string()))
}

/// 按自然版本号降序键解析目录名中的数字段，保证 `147.0` 排在 `146.0`、`1208` 排在 `999` 之前。
#[cfg(any(target_os = "macos", test))]
fn version_sort_key(name: &str) -> Vec<u64> {
    let mut nums = Vec::new();
    let mut cur: Option<u64> = None;
    for b in name.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = cur.take() {
            nums.push(n);
        }
    }
    if let Some(n) = cur {
        nums.push(n);
    }
    nums
}

/// 扫描 Puppeteer / Playwright 缓存中独立 Bundle ID 的 Chrome for Testing / Chromium，
/// 避免在 macOS 上以 `--headless=new` 启动 `/Applications/Google Chrome.app` 抢占用户日常 Chrome 图标。
#[cfg(any(target_os = "macos", test))]
fn find_cached_macos_chromium(home: &Path) -> Option<PathBuf> {
    let mut hits: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    let puppeteer = home.join(".cache/puppeteer/chrome");
    if let Ok(entries) = std::fs::read_dir(&puppeteer) {
        for entry in entries.flatten() {
            let dir = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            for sub in [
                "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            ] {
                let bin = dir.join(sub);
                if mesh_execution::is_executable(&bin) {
                    hits.push((version_sort_key(&name), bin));
                }
            }
        }
    }
    for base in [
        home.join("Library/Caches/ms-playwright"),
        home.join(".cache/ms-playwright"),
    ] {
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("chromium-") {
                    continue;
                }
                let dir = entry.path();
                for sub in [
                    "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                    "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
                    "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
                ] {
                    let bin = dir.join(sub);
                    if mesh_execution::is_executable(&bin) {
                        hits.push((version_sort_key(&name), bin));
                    }
                }
            }
        }
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter().next().map(|(_, p)| p)
}

fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("MESHAGENT_CHROME_BIN") {
        let p = PathBuf::from(custom.trim());
        if mesh_execution::is_executable(&p) {
            return Some(p);
        }
    }
    #[cfg(target_os = "macos")]
    {
        // macOS 优先使用独立 Bundle ID 的专用内核，杜绝后台无头实例抢占用户日常 Google Chrome.app。
        for c in [
            "/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        ] {
            let p = PathBuf::from(c);
            if mesh_execution::is_executable(&p) {
                return Some(p);
            }
        }
        if let Some(home) = crate::util::home_dir()
            && let Some(cached) = find_cached_macos_chromium(&home)
        {
            return Some(cached);
        }
    }
    #[cfg(windows)]
    for base in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
    {
        for suffix in [
            "Google/Chrome/Application/chrome.exe",
            "Microsoft/Edge/Application/msedge.exe",
            "Chromium/Application/chrome.exe",
            "Chromium/Application/chromium.exe",
        ] {
            let path = base.join(suffix);
            if mesh_execution::is_executable(&path) {
                return Some(path);
            }
        }
    }
    let candidates: &[&str] = &[
        #[cfg(target_os = "macos")]
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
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
        if mesh_execution::is_executable(&p) {
            return Some(p);
        }
    }
    for name in [
        #[cfg(windows)]
        "chrome",
        #[cfg(windows)]
        "msedge",
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
    ] {
        if let Some(found) = mesh_execution::find_binary(name) {
            return Some(found);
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

    #[test]
    fn cached_macos_chromium_prefers_newest_isolated_binary() {
        let home = std::env::temp_dir().join(format!("mesh-cft-{}", uuid::Uuid::new_v4()));
        let old = home.join(
            ".cache/puppeteer/chrome/mac_arm-146.0.7680.153/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        );
        let newest = home.join(
            ".cache/puppeteer/chrome/mac_arm-147.0.7727.57/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        );
        let _ = std::fs::create_dir_all(old.parent().unwrap_or(&home));
        let _ = std::fs::create_dir_all(newest.parent().unwrap_or(&home));
        std::fs::write(&old, b"").expect("write old");
        std::fs::write(&newest, b"").expect("write newest");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&old, exec.clone()).expect("chmod old");
            // 未赋予可执行权限的 newest 应被跳过，优先命中可执行的 old。
            assert_eq!(
                find_cached_macos_chromium(&home).as_deref(),
                Some(old.as_path())
            );
            std::fs::set_permissions(&newest, exec).expect("chmod newest");
        }
        assert_eq!(
            find_cached_macos_chromium(&home).as_deref(),
            Some(newest.as_path())
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    #[ignore = "需要本机安装 Chrome，用于真机冒烟验证"]
    async fn real_chrome_ensure_attach_receives_frame_and_shuts_down() {
        let dir = std::env::temp_dir().join(format!("mesh-chrome-smoke-{}", uuid::Uuid::new_v4()));
        let (tx, _rx) = broadcast::channel(32);
        let mgr = WebPreviewManager::new(dir.clone(), tx);
        let before = mgr.browser_status().await.expect("before");
        assert_eq!(before.port, 0);
        assert!(before.targets.is_empty());

        let browser = launch_isolated_test_browser(&dir)
            .await
            .expect("launch_isolated_test_browser");
        let isolated_port = browser.port;
        assert!(dir.join("test-profile").is_dir());
        assert!(!dir.join("browser-profile").exists());
        mgr.attach_managed_for_test(browser).await;

        let info = mgr.ensure_browser().await.expect("ensure_browser");
        assert_eq!(info.port, isolated_port);
        assert!(!dir.join("browser-profile").exists());

        let first = mgr
            .cdp_new_tab_for_session(isolated_port, None, "s1")
            .await
            .expect("first tab");
        let ws_prefix = format!("ws://127.0.0.1:{isolated_port}/devtools/page/");
        assert!(first.ws_url.starts_with(&ws_prefix));
        let vp = crate::workspace::CdpViewport::from_request(1280, 800, Some(2), Some(false));
        let frames = mgr.web_frames(uuid::Uuid::nil()).await;
        mgr.cdp_attach(uuid::Uuid::nil(), "s1", "s1", "t1", &first.ws_url, vp)
            .await
            .expect("cdp_attach");

        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let env = frames.recv().await;
                if env.session_id.as_deref() == Some("s1")
                    && let Event::WebScreencastFrame {
                        tab_id,
                        image_base64,
                        width,
                        height,
                        ..
                    } = env.event
                    && tab_id == "t1"
                {
                    return (image_base64.len(), width, height);
                }
            }
        })
        .await
        .expect("must receive first JPEG frame within 5s");
        assert!(frame.0 > 100 && frame.1 > 0 && frame.2 > 0);

        let created = mgr
            .cdp_new_tab_for_session(isolated_port, Some("https://example.com"), "s1")
            .await
            .expect("new tab");
        assert!(created.ws_url.starts_with(&ws_prefix));
        let targets_after_create = mgr
            .cdp_targets(isolated_port)
            .await
            .expect("targets after create");
        assert!(targets_after_create.iter().any(|t| t.id == created.id));
        cdp_close_tab(isolated_port, &created.id)
            .await
            .expect("close tab");
        let targets_after_close = mgr
            .cdp_targets(isolated_port)
            .await
            .expect("targets after close");
        assert!(!targets_after_close.iter().any(|t| t.id == created.id));

        mgr.close_browser().await;
        let after = mgr.browser_status().await.expect("after");
        assert_eq!(after.port, 0);
        assert!(after.targets.is_empty());
        assert!(
            !probe_cdp_port(isolated_port).await,
            "隔离测试 Chrome 关闭后不应继续监听回环调试端口"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
