//! 网页实况故障恢复：先判定单页故障，确认整个自有浏览器失去渲染能力后才重启。

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::{WebPreviewManager, connect_cdp_socket};
use crate::workspace::web_browser::{
    cdp_close_tab, cdp_create_tab, discover_existing_cdp, launch_managed_browser, probe_cdp_port,
    request_browser_close,
};
use crate::workspace::web_cdp::parse_cdp_target;
use crate::workspace::web_http::normalize_loopback_ws_url;

const RECOVER_COOLDOWN_MS: u64 = 15_000;
const RENDER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// 在原页面抓一帧，只判断能否渲染，避免读取或保存用户网页内容。
async fn page_renders(ws_url: &str, reset_blank: bool) -> bool {
    tokio::time::timeout(RENDER_PROBE_TIMEOUT, async {
        let Ok(url) = normalize_loopback_ws_url(ws_url) else { return false };
        let Ok(mut ws) = connect_cdp_socket(&url).await else { return false };
        let mut id = 1_u64;
        if reset_blank {
            let msg = json!({"id":id,"method":"Page.navigate","params":{"url":"about:blank"}});
            if ws.send(Message::Text(msg.to_string().into())).await.is_err() { return false }
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(text) = msg
                    && let Ok(result) = serde_json::from_str::<Value>(&text)
                    && result.get("id").and_then(Value::as_u64) == Some(id)
                {
                    if result.get("error").is_some() || result.pointer("/result/errorText").is_some() {
                        return false;
                    }
                    break;
                }
            }
            id += 1;
        }
        let shot = json!({"id":id,"method":"Page.captureScreenshot","params":{"format":"jpeg","quality":30,"captureBeyondViewport":false}});
        if ws.send(Message::Text(shot.to_string().into())).await.is_err() { return false }
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg
                && let Ok(result) = serde_json::from_str::<Value>(&text)
                && result.get("id").and_then(Value::as_u64) == Some(id)
            {
                return result.pointer("/result/data").and_then(Value::as_str).is_some_and(|data| !data.is_empty());
            }
        }
        false
    }).await.unwrap_or(false)
}

/// Chrome 可能由另一个会话的 MCP 并发启动。子进程因配置锁退出时，短暂等待已启动实例就绪。
pub(super) async fn discover_after_launch_race() -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(info) = discover_existing_cdp().await {
            return Some(info);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

impl WebPreviewManager {
    pub(super) async fn recover_unhealthy_headless_browser(
        &self,
        owner_id: &str,
        port: u16,
        failed_target: &str,
    ) {
        // 浏览器锁串行化恢复与归档。确认仍是同一实例、同一归属后才占用冷却窗口。
        let mut guard = self.browser.lock().await;
        if self.last_port.load(Ordering::Relaxed) != port
            || guard.as_ref().is_some_and(|browser| browser.port != port)
            || (!failed_target.is_empty()
                && self.tab_owners.lock().await.owner_of(failed_target) != Some(owner_id))
        {
            return;
        }
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        if now_ms.saturating_sub(self.last_recover_ms.load(Ordering::Relaxed)) < RECOVER_COOLDOWN_MS
        {
            return;
        }
        self.last_recover_ms.store(now_ms, Ordering::Relaxed);

        if let Ok(targets) = self.raw_cdp_targets(port).await {
            // 先保存已提交的地址。关闭整个实例时 Chrome 会逐个销毁 target。
            for target in &targets {
                self.tab_owners
                    .lock()
                    .await
                    .update_url(&target.id, &target.url);
            }
            // 下载留下的空白标签可以原地恢复，不破坏其它会话的页面与登录态。
            if let Some(target) = targets
                .iter()
                .find(|t| t.id == failed_target && t.url == "about:blank")
                && self.tab_owners.lock().await.owner_of(&target.id) == Some(owner_id)
                && page_renders(&target.ws_url, true).await
            {
                self.notify_targets_changed(owner_id, Some(target.id.clone()));
                return;
            }
            for target in targets.iter().filter(|t| t.id != failed_target).take(3) {
                if page_renders(&target.ws_url, false).await {
                    tracing::warn!(port, "其它页面渲染正常，保留共享浏览器");
                    return;
                }
            }
        }
        // 原页面可能全部在加载或已失效；使用独立空白页二次确认浏览器渲染能力。
        if let Ok(item) = cdp_create_tab(port, None).await
            && let Some(probe) = parse_cdp_target(&item)
        {
            let healthy = page_renders(&probe.ws_url, false).await;
            let _ = cdp_close_tab(port, &probe.id).await;
            if healthy {
                return;
            }
        }

        let closed = if let Some(mut managed) = guard.take() {
            let stopped = managed.shutdown().await;
            if !stopped {
                *guard = Some(managed);
            }
            stopped
        } else {
            close_owned_detached(port, &self.data_dir).await
                || (self.tab_owners.lock().await.is_managed()
                    && probe_cdp_port(port).await.is_none())
        };
        if !closed {
            return;
        }
        tracing::warn!(port, "已确认托管浏览器渲染故障并正常退出，正在恢复");
        let next_port = match launch_managed_browser(&self.data_dir).await {
            Ok(launched) => {
                let next_port = launched.port;
                *guard = Some(launched);
                next_port
            }
            Err(err) => {
                if let Some((live_port, _)) = discover_after_launch_race().await
                    && is_owned_detached_browser(live_port, &self.data_dir).await
                {
                    live_port
                } else {
                    tracing::error!("托管浏览器恢复失败: {err}");
                    return;
                }
            }
        };
        let owner = (!owner_id.is_empty()).then_some(owner_id);
        match self.activate_browser(next_port, true, owner).await {
            Ok(targets) => {
                if let Some(owner) = owner {
                    self.notify_targets_changed(
                        owner,
                        targets.first().map(|target| target.id.clone()),
                    );
                }
            }
            Err(err) => tracing::error!("恢复托管浏览器标签失败: {err}"),
        }
    }
}

#[cfg(unix)]
fn singleton_pid(profile: &Path) -> Option<u32> {
    let link = std::fs::read_link(profile.join("SingletonLock")).ok()?;
    parse_singleton_lock_pid(link.to_str()?)
}

#[cfg(unix)]
fn parse_singleton_lock_pid(target: &str) -> Option<u32> {
    let pid: u32 = target.rsplit('-').next()?.parse().ok()?;
    (pid > 1).then_some(pid)
}

#[cfg(unix)]
fn owns_browser_command(command: &str, profile: &Path, port: u16) -> bool {
    let cmd = command.trim();
    let executable = cmd.split(" --").next().unwrap_or("");
    let name = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_arg = |arg: &str| {
        cmd.match_indices(arg).any(|(i, _)| {
            cmd[..i].ends_with(' ')
                && cmd[i + arg.len()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
    };
    (name.contains("chrome")
        || name.contains("chromium")
        || name.contains("edge")
        || name.contains("brave"))
        && (has_arg("--headless") || has_arg("--headless=new"))
        && has_arg(&format!("--user-data-dir={}", profile.display()))
        && has_arg(&format!("--remote-debugging-port={port}"))
}

/// Some(false) 表示原进程已退出或 PID 已复用；None 为探测失败，不能据此判断进程已退出。
#[cfg(unix)]
async fn owned_process_alive(pid: u32, profile: &Path, port: u16) -> Option<bool> {
    let output = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::process::Command::new("ps")
            .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if output.status.success() {
        Some(owns_browser_command(
            &String::from_utf8_lossy(&output.stdout),
            profile,
            port,
        ))
    } else if output.status.code() == Some(1) {
        Some(false)
    } else {
        None
    }
}

#[cfg(unix)]
async fn wait_for_owned_exit(pid: u32, profile: &Path, port: u16) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if owned_process_alive(pid, profile, port).await == Some(false)
            && matches!(
                tokio::time::timeout(
                    Duration::from_millis(250),
                    tokio::net::TcpStream::connect(("127.0.0.1", port))
                )
                .await,
                Ok(Err(_))
            )
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn is_owned_detached_browser(port: u16, data_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        let profile = data_dir.join("browser-profile");
        let Some(pid) = singleton_pid(&profile) else {
            return false;
        };
        owned_process_alive(pid, &profile, port).await == Some(true)
    }
    #[cfg(not(unix))]
    {
        let _ = (port, data_dir);
        false
    }
}

/// 配置锁与实际进程身份一致才允许退出独立托管实例；端口瞬时不可用不能当作退出成功。
async fn close_owned_detached(port: u16, data_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        let profile = data_dir.join("browser-profile");
        let Some(pid) = singleton_pid(&profile) else {
            return false;
        };
        if owned_process_alive(pid, &profile, port).await != Some(true) {
            return false;
        }
        request_browser_close(port).await;
        if wait_for_owned_exit(pid, &profile, port).await {
            return true;
        }
        if singleton_pid(&profile) == Some(pid)
            && owned_process_alive(pid, &profile, port).await == Some(true)
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                tokio::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .output(),
            )
            .await;
        }
        wait_for_owned_exit(pid, &profile, port).await
    }
    #[cfg(not(unix))]
    {
        let _ = (port, data_dir);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn healthy_shared_page_prevents_browser_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::{broadcast, oneshot};
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let targets = json!([
                {"id":"failed", "type":"page","url":"https://example.test/failed","title":"failed",
                 "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/failed")},
                {"id":"healthy","type":"page","url":"https://example.test/healthy","title":"healthy",
                 "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/healthy")}
            ]).to_string();
            let (complete_tx, complete_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0_u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let len = socket.read(&mut buf).await.unwrap();
                    assert!(len > 0);
                    request.extend_from_slice(&buf[..len]);
                }
                assert!(request.starts_with(b"GET /json/list"));
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{targets}",targets.len()).as_bytes()).await.unwrap();
                drop(socket);
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let message = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let command: Value = serde_json::from_str(&message).unwrap();
                assert_eq!(command["method"], "Page.captureScreenshot");
                ws.send(Message::Text(json!({"id":command["id"],"result":{"data":"normal-frame"}}).to_string().into())).await.unwrap();
                // 如果健康页面仍被误判故障，后续新建探针或重启会尝试额外访问 CDP。
                tokio::select! {
                    result = listener.accept() => panic!("正常共享浏览器不应继续重启探测: {result:?}"),
                    _ = complete_rx => {}
                }
            });
            let dir = std::env::temp_dir().join(format!("mesh-recovery-{}", uuid::Uuid::new_v4()));
            let (tx, _) = broadcast::channel(8);
            let manager = WebPreviewManager::new(dir.clone(), tx);
            manager.last_port.store(port, Ordering::Relaxed);
            manager
                .tab_owners
                .lock()
                .await
                .register("failed", "owner", Some("https://example.test/failed"));
            manager
                .recover_unhealthy_headless_browser("owner", port, "failed")
                .await;
            complete_tx.send(()).unwrap();
            server.await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }).await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn parses_singleton_lock_pid_safely() {
        assert_eq!(
            parse_singleton_lock_pid("dev-host.local-86584"),
            Some(86584)
        );
        assert_eq!(parse_singleton_lock_pid("host-1"), None);
        assert_eq!(parse_singleton_lock_pid("invalid"), None);
    }

    #[cfg(unix)]
    #[test]
    fn only_owned_browser_command_can_be_restarted() {
        let profile = Path::new("/tmp/mesh browser/browser-profile");
        let command = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless=new --remote-debugging-port=9222 --user-data-dir=/tmp/mesh browser/browser-profile";
        assert!(owns_browser_command(command, profile, 9222));
        assert!(!owns_browser_command(command, profile, 9223));
        assert!(!owns_browser_command(
            command,
            Path::new("/tmp/other-profile"),
            9222
        ));
        assert!(!owns_browser_command(
            &command.replace("--headless=new ", ""),
            profile,
            9222
        ));
    }

    #[tokio::test]
    async fn archived_owner_callback_does_not_probe_or_recover_browser() {
        use tokio::net::TcpListener;
        use tokio::sync::{broadcast, oneshot};
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (complete_tx, complete_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                tokio::select! {
                    result = listener.accept() => {
                        panic!("已归档标签的迟到恢复回调不应再探测或重启浏览器: {result:?}")
                    }
                    _ = complete_rx => {}
                }
            });
            let dir = std::env::temp_dir()
                .join(format!("mesh-recovery-archived-{}", uuid::Uuid::new_v4()));
            let (tx, mut rx) = broadcast::channel(8);
            let manager = WebPreviewManager::new(dir.clone(), tx);
            let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/shared");
            manager.last_port.store(port, Ordering::Relaxed);
            {
                let mut owners = manager.tab_owners.lock().await;
                owners.select_browser(&browser_url, true, &[]);
                owners.register("t-a", "root-a", Some("https://a.test"));
            }

            // 场景 1：归档已移除归属，迟到恢复回调必须直接退出且不消耗冷却窗口。
            manager.tab_owners.lock().await.take_owner_tabs("root-a");
            manager
                .recover_unhealthy_headless_browser("root-a", port, "t-a")
                .await;
            assert_eq!(manager.last_recover_ms.load(Ordering::SeqCst), 0);
            assert!(rx.try_recv().is_err());

            // 场景 2：恢复回调等待 browser 锁期间，归档移除归属；
            // 拿锁后必须先核对归属再决定是否恢复，绝不探测/重启或重建已归档标签。
            manager
                .tab_owners
                .lock()
                .await
                .register("t-a", "root-a", Some("https://a.test"));
            let guard = manager.browser.lock().await;
            let recover = manager.recover_unhealthy_headless_browser("root-a", port, "t-a");
            tokio::pin!(recover);
            assert!(futures_util::poll!(&mut recover).is_pending());
            manager.tab_owners.lock().await.take_owner_tabs("root-a");
            drop(guard);
            recover.await;

            assert_eq!(manager.last_recover_ms.load(Ordering::SeqCst), 0);
            assert_eq!(manager.tab_owners.lock().await.owner_of("t-a"), None);
            assert!(rx.try_recv().is_err());

            complete_tx.send(()).unwrap();
            server.await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await
        .unwrap();
    }
}
