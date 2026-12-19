//! 宿主机真 Chrome 窗口模式判定、标签前置激活与历史前进/后退 CDP 辅助。
//!
//! 其中基于 `osascript` 的窗口前置激活与隐藏仅 macOS 生效，其他平台降级为 no-op。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::WebCdpNavAction;
use serde_json::{Value, json};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, normalize_loopback_ws_url, validate_cdp_navigate_url,
};

/// 默认以纯无头后台 Chrome（`--headless=new`）运行，不额外弹出桌面窗口、绝不抢占用户窗口焦点；
/// 仅当显式设置 `MESHAGENT_CHROME_HEADED=1` 时才开启可见窗口（排查专用）。
pub(super) fn should_launch_headed() -> bool {
    if env_flag("MESHAGENT_CHROME_HEADLESS") {
        return false;
    }
    env_flag("MESHAGENT_CHROME_HEADED")
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// 在 macOS 上记录启动托管浏览器前的前台应用 PID，供后台冷启动后归还焦点、避免打断用户。
pub(super) async fn capture_frontmost_pid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("osascript");
        cmd.args([
            "-l",
            "JavaScript",
            "-e",
            "ObjC.import('AppKit'); $.NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_millis(1200), cmd.output())
            .await
            .ok()?
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 在 macOS 上经 AppKit 精准前置指定 PID 的应用窗口（无需系统辅助功能权限）。
pub(super) async fn activate_os_pid(pid: u32) {
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "ObjC.import('AppKit'); var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}); if (app) {{ try {{ app.unhide; }} catch (e) {{}} app.activateWithOptions(3); }}"
        );
        let mut cmd = tokio::process::Command::new("osascript");
        cmd.args(["-l", "JavaScript", "-e", &script])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
    }
}

/// 发送单条 CDP 指令并在超时内读取对应响应（可选顺带缓存期间收到的事件）。
pub(super) async fn cdp_call_buffered<S>(
    ws: &mut WebSocketStream<S>,
    id: u64,
    method: &str,
    params: Value,
    timeout: Duration,
    mut buffered: Option<&mut Vec<Value>>,
) -> Result<Value, WorkspaceError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, async {
        let req = Message::Text(
            json!({ "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        );
        ws.send(req)
            .await
            .map_err(|err| WorkspaceError::BrowserConnection(err.to_string()))?;
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message
                && let Ok(payload) = serde_json::from_str::<Value>(&text)
            {
                if payload.get("id").and_then(Value::as_u64) == Some(id) {
                    return if let Some(err) = payload.get("error") {
                        Err(WorkspaceError::BrowserConnection(err.to_string()))
                    } else {
                        Ok(payload)
                    };
                }
                if let Some(events) = buffered.as_deref_mut()
                    && payload.get("method").is_some()
                {
                    events.push(payload);
                }
            }
        }
        Err(WorkspaceError::BrowserConnection("浏览器连接已关闭".into()))
    })
    .await
    .map_err(|_| WorkspaceError::BrowserConnection("浏览器指令超时".into()))?
}

/// 发送单条 CDP 指令并在超时内读取对应响应。
pub(super) async fn cdp_call_once<S>(
    ws: &mut WebSocketStream<S>,
    id: u64,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, WorkspaceError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    cdp_call_buffered(ws, id, method, params, timeout, None).await
}

/// 从 `Page.getNavigationHistory` 响应中按偏移量（-1 后退 / +1 前进）解析目标历史条目 ID。
pub(super) fn history_target_entry(val: &Value, delta: i64) -> Option<i64> {
    let cur = val.pointer("/result/currentIndex")?.as_i64()?;
    let entries = val.pointer("/result/entries")?.as_array()?;
    let idx = usize::try_from(cur + delta).ok()?;
    entries.get(idx)?.get("id")?.as_i64()
}

/// 通过 CDP 原生历史记录执行后退（`delta = -1`）或前进（`delta = 1`），不受页面焦点或跨域框架影响。
pub(super) async fn cdp_navigate_history_step<S>(
    ws: &mut WebSocketStream<S>,
    next_id: &mut u64,
    delta: i64,
) -> Result<(), WorkspaceError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let hist_id = *next_id;
    *next_id += 1;
    let res = cdp_call_once(
        ws,
        hist_id,
        "Page.getNavigationHistory",
        json!({}),
        HTTP_TIMEOUT,
    )
    .await?;
    let Some(entry_id) = history_target_entry(&res, delta) else {
        return Ok(());
    };
    let nav_id = *next_id;
    *next_id += 1;
    let _ = cdp_call_once(
        ws,
        nav_id,
        "Page.navigateToHistoryEntry",
        json!({ "entryId": entry_id }),
        HTTP_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// 在宿主机真实 Chrome 窗口中激活目标标签页：清理可能残留的移动端视口覆写、可选执行导航、恢复最小化窗口并前置应用。
pub(super) async fn focus_page_in_window(
    browser_ws_url: Option<&str>,
    target_id: &str,
    page_ws_url: &str,
    action: Option<WebCdpNavAction>,
    chrome_pid: Option<u32>,
) -> Result<(), WorkspaceError> {
    let safe_page = normalize_loopback_ws_url(page_ws_url)?;
    let (mut page_ws, _) =
        tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::connect_async(&safe_page))
            .await
            .map_err(|_| WorkspaceError::BrowserConnection("连接浏览器标签超时".into()))?
            .map_err(|err| {
                WorkspaceError::BrowserConnection(format!("连接浏览器标签失败: {err}"))
            })?;

    let mut id: u64 = 1;
    // 清理可能由手机端或内嵌预览留下的视口覆写，保证真 Chrome 窗口始终按桌面原生分辨率排版。
    let _ = cdp_call_once(
        &mut page_ws,
        id,
        "Emulation.clearDeviceMetricsOverride",
        json!({}),
        HTTP_TIMEOUT,
    )
    .await;
    id += 1;
    let _ = cdp_call_once(
        &mut page_ws,
        id,
        "Page.bringToFront",
        json!({}),
        HTTP_TIMEOUT,
    )
    .await;
    id += 1;

    if let Some(nav) = action {
        match nav {
            WebCdpNavAction::Goto { url } => {
                let safe_url = validate_cdp_navigate_url(&url)?;
                let _ = cdp_call_once(
                    &mut page_ws,
                    id,
                    "Page.navigate",
                    json!({ "url": safe_url }),
                    HTTP_TIMEOUT,
                )
                .await?;
            }
            WebCdpNavAction::Reload => {
                let _ =
                    cdp_call_once(&mut page_ws, id, "Page.reload", json!({}), HTTP_TIMEOUT).await?;
            }
            WebCdpNavAction::Back => {
                cdp_navigate_history_step(&mut page_ws, &mut id, -1).await?;
            }
            WebCdpNavAction::Forward => {
                cdp_navigate_history_step(&mut page_ws, &mut id, 1).await?;
            }
        }
    }
    let _ = page_ws.close(None).await;

    // 若窗口曾被手动最小化到程序坞，仅在 minimized 时恢复 normal，不破坏用户的平铺/最大化位置。
    if let Some(raw_bws) = browser_ws_url
        && let Ok(safe_bws) = normalize_loopback_ws_url(raw_bws)
        && let Ok(Ok((mut bws, _))) =
            tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::connect_async(&safe_bws)).await
    {
        if let Ok(win) = cdp_call_once(
            &mut bws,
            1,
            "Browser.getWindowForTarget",
            json!({ "targetId": target_id }),
            HTTP_TIMEOUT,
        )
        .await
            && let Some(window_id) = win.pointer("/result/windowId").and_then(Value::as_i64)
            && win
                .pointer("/result/bounds/windowState")
                .and_then(Value::as_str)
                == Some("minimized")
        {
            let _ = cdp_call_once(
                &mut bws,
                2,
                "Browser.setWindowBounds",
                json!({ "windowId": window_id, "bounds": { "windowState": "normal" } }),
                HTTP_TIMEOUT,
            )
            .await;
        }
        let _ = bws.close(None).await;
    }

    if let Some(pid) = chrome_pid {
        activate_os_pid(pid).await;
    }
    Ok(())
}

/// 探测指定 CDP 页面是否仍具备基本渲染能力（用于区分单页加载慢与整个浏览器失去渲染能力）。
pub(super) async fn page_renders(ws_url: &str, reset_blank: bool, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async {
        let safe_url = normalize_loopback_ws_url(ws_url).ok()?;
        let (mut ws, _) = tokio_tungstenite::connect_async(&safe_url).await.ok()?;
        let mut id = 1_u64;
        if reset_blank {
            let res = cdp_call_once(
                &mut ws,
                id,
                "Page.navigate",
                json!({ "url": "about:blank" }),
                timeout,
            )
            .await
            .ok()?;
            if res.pointer("/result/errorText").is_some() {
                return Some(false);
            }
            id += 1;
        }
        let res = cdp_call_once(
            &mut ws,
            id,
            "Page.captureScreenshot",
            json!({"format": "jpeg", "quality": 30, "captureBeyondViewport": false}),
            timeout,
        )
        .await
        .ok()?;
        Some(
            res.pointer("/result/data")
                .and_then(Value::as_str)
                .is_some_and(|d| !d.is_empty()),
        )
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::should_launch_headed;

    #[test]
    fn defaults_to_headless_without_extra_desktop_window() {
        if std::env::var_os("MESHAGENT_CHROME_HEADED").is_none() {
            assert!(!should_launch_headed());
        }
    }
}
