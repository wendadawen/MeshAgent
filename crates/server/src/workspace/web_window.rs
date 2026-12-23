//! 托管无头 Chrome 的单次 CDP 请求、历史前进/后退与渲染探活辅助。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::normalize_loopback_ws_url;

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
