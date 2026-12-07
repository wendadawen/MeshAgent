//! 第 5 期网页标签后端：本机 loopback 开发端口 HTTP 代理 + 本机 CDP 调试端口 screencast 实况桥接。
//!
//! 严格安全边界：仅允许访问 `127.0.0.1` / `localhost` / `[::1]`，杜绝 SSRF；零内置浏览器依赖，保持核心纯净。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{
    CdpTargetInfo, Event, EventEnvelope, WebCdpInputEvent, WebCdpNavAction, WebProxyResponse,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

enum CdpControl {
    Input(WebCdpInputEvent),
    Navigate(WebCdpNavAction),
    Detach,
}

struct CdpSessionHandle {
    session_id: String,
    ctrl_tx: mpsc::UnboundedSender<CdpControl>,
}

/// 网页代理与 CDP 推流桥接管理器。
#[derive(Clone)]
pub struct WebPreviewManager {
    cdp_tabs: Arc<Mutex<HashMap<String, CdpSessionHandle>>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl WebPreviewManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            ephemeral_tx,
        }
    }

    /// 经 Hub 抓取本机 loopback HTTP 开发服务页面（手机与桌面端共用）。
    pub async fn proxy_fetch(&self, raw_url: &str) -> Result<WebProxyResponse, WorkspaceError> {
        let parsed = parse_loopback_http_url(raw_url)?;
        let (status, content_type, body_bytes) =
            loopback_http_get(&parsed.host, parsed.port, &parsed.path_and_query).await?;
        let is_text = content_type.starts_with("text/")
            || content_type.contains("json")
            || content_type.contains("xml")
            || content_type.contains("javascript")
            || content_type.contains("svg");
        let final_url = format!(
            "http://{}:{}{}",
            parsed.host, parsed.port, parsed.path_and_query
        );
        if is_text {
            let mut text = String::from_utf8_lossy(&body_bytes).into_owned();
            if content_type.contains("html") {
                let base_href = format!("http://{}:{}/", parsed.host, parsed.port);
                text = inject_base_tag(&text, &base_href);
            }
            Ok(WebProxyResponse {
                status,
                content_type,
                body: text,
                is_base64: false,
                final_url,
            })
        } else {
            Ok(WebProxyResponse {
                status,
                content_type,
                body: BASE64.encode(&body_bytes),
                is_base64: true,
                final_url,
            })
        }
    }

    /// 查询 Hub 本机 CDP 调试端口（如 9222）上的可附着浏览器页面列表。
    pub async fn cdp_targets(&self, port: u16) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        if port == 0 {
            return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
        }
        let (status, _, bytes) = loopback_http_get("127.0.0.1", port, "/json/list").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP 端口 {port} 返回状态码 {status}"
            )));
        }
        let list: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
        let mut out = Vec::new();
        for item in list {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            if kind != "page" {
                continue;
            }
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(ws_url) = item.get("webSocketDebuggerUrl").and_then(Value::as_str) else {
                continue;
            };
            if !is_loopback_ws_url(ws_url) {
                continue;
            }
            out.push(CdpTargetInfo {
                id: id.to_owned(),
                title: item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("未命名页面")
                    .to_owned(),
                url: item
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                ws_url: ws_url.to_owned(),
            });
        }
        Ok(out)
    }

    /// 附着指定 CDP 页面并开启按需 JPEG screencast 推流。
    pub async fn cdp_attach(
        &self,
        session_id: &str,
        tab_id: &str,
        ws_url: &str,
        max_width: u32,
        max_height: u32,
    ) -> Result<(), WorkspaceError> {
        if !is_loopback_ws_url(ws_url) {
            return Err(WorkspaceError::InvalidPath(
                "仅允许附着本机 loopback CDP 地址".into(),
            ));
        }
        self.cdp_detach(tab_id).await;

        let (ws_stream, _) =
            tokio::time::timeout(HTTP_TIMEOUT, tokio_tungstenite::connect_async(ws_url))
                .await
                .map_err(|_| WorkspaceError::Io("连接 CDP WebSocket 超时".into()))?
                .map_err(|err| WorkspaceError::Io(format!("连接 CDP WebSocket 失败: {err}")))?;

        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        self.cdp_tabs.lock().await.insert(
            tab_id.to_owned(),
            CdpSessionHandle {
                session_id: session_id.to_owned(),
                ctrl_tx,
            },
        );

        let tabs = Arc::clone(&self.cdp_tabs);
        let ephemeral_tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        let tid = tab_id.to_owned();
        let w = max_width.clamp(320, 1920);
        let h = max_height.clamp(240, 1280);

        tokio::spawn(async move {
            run_cdp_loop(ws_stream, ctrl_rx, ephemeral_tx, sid, tid.clone(), w, h).await;
            tabs.lock().await.remove(&tid);
        });
        Ok(())
    }

    pub async fn cdp_detach(&self, tab_id: &str) {
        if let Some(handle) = self.cdp_tabs.lock().await.remove(tab_id) {
            let _ = handle.ctrl_tx.send(CdpControl::Detach);
        }
    }

    pub async fn cdp_input(
        &self,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        let map = self.cdp_tabs.lock().await;
        let handle = map
            .get(tab_id)
            .ok_or_else(|| WorkspaceError::NotFound(format!("未附着 CDP 标签: {tab_id}")))?;
        handle
            .ctrl_tx
            .send(CdpControl::Input(input))
            .map_err(|_| WorkspaceError::Io("CDP 会话已断开".into()))
    }

    pub async fn cdp_navigate(
        &self,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        let map = self.cdp_tabs.lock().await;
        let handle = map
            .get(tab_id)
            .ok_or_else(|| WorkspaceError::NotFound(format!("未附着 CDP 标签: {tab_id}")))?;
        handle
            .ctrl_tx
            .send(CdpControl::Navigate(action))
            .map_err(|_| WorkspaceError::Io("CDP 会话已断开".into()))
    }

    pub async fn detach_for_session(&self, session_id: &str) {
        let ids: Vec<String> = {
            let map = self.cdp_tabs.lock().await;
            map.iter()
                .filter(|(_, h)| h.session_id == session_id)
                .map(|(k, _)| k.clone())
                .collect()
        };
        for id in ids {
            self.cdp_detach(&id).await;
        }
    }

    pub async fn shutdown_all(&self) {
        let handles: Vec<CdpSessionHandle> = {
            let mut map = self.cdp_tabs.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for h in handles {
            let _ = h.ctrl_tx.send(CdpControl::Detach);
        }
    }
}

async fn run_cdp_loop<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut ctrl_rx: mpsc::UnboundedReceiver<CdpControl>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
    session_id: String,
    tab_id: String,
    max_width: u32,
    max_height: u32,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let mut next_id: u64 = 1;
    let send_cmd = |id: u64, method: &str, params: Value| {
        Message::Text(
            json!({ "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        )
    };

    let init_msgs = [
        send_cmd(next_id, "Page.enable", json!({})),
        send_cmd(
            next_id + 1,
            "Page.startScreencast",
            json!({
                "format": "jpeg",
                "quality": 65,
                "maxWidth": max_width,
                "maxHeight": max_height,
                "everyNthFrame": 2
            }),
        ),
    ];
    next_id += 2;
    for msg in init_msgs {
        if sink.send(msg).await.is_err() {
            return;
        }
    }

    let mut cur_url = String::new();
    let mut cur_title = String::new();

    loop {
        tokio::select! {
            ctrl = ctrl_rx.recv() => {
                match ctrl {
                    None | Some(CdpControl::Detach) => {
                        let _ = sink.send(send_cmd(next_id, "Page.stopScreencast", json!({}))).await;
                        break;
                    }
                    Some(CdpControl::Input(ev)) => {
                        for (method, params) in cdp_input_messages(ev) {
                            let msg = send_cmd(next_id, method, params);
                            next_id += 1;
                            if sink.send(msg).await.is_err() {
                                return;
                            }
                        }
                    }
                    Some(CdpControl::Navigate(act)) => {
                        let (method, params) = match act {
                            WebCdpNavAction::Goto { url } => ("Page.navigate", json!({ "url": url })),
                            WebCdpNavAction::Reload => ("Page.reload", json!({})),
                            WebCdpNavAction::Back => (
                                "Runtime.evaluate",
                                json!({ "expression": "history.back()" }),
                            ),
                        };
                        let msg = send_cmd(next_id, method, params);
                        next_id += 1;
                        if sink.send(msg).await.is_err() {
                            return;
                        }
                    }
                }
            }
            frame = stream.next() => {
                let Some(Ok(Message::Text(text))) = frame else {
                    break;
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "Page.frameNavigated" {
                    if let Some(u) = val.pointer("/params/frame/url").and_then(Value::as_str) {
                        cur_url = u.to_owned();
                    }
                    continue;
                }
                if method == "Page.screencastFrame" {
                    let Some(params) = val.get("params") else {
                        continue;
                    };
                    let sid_num = params.get("sessionId").and_then(Value::as_i64).unwrap_or(0);
                    let ack = send_cmd(next_id, "Page.screencastFrameAck", json!({ "sessionId": sid_num }));
                    next_id += 1;
                    let _ = sink.send(ack).await;

                    if let Some(data) = params.get("data").and_then(Value::as_str) {
                        let width = params
                            .pointer("/metadata/deviceWidth")
                            .and_then(Value::as_u64)
                            .unwrap_or(max_width as u64) as u32;
                        let height = params
                            .pointer("/metadata/deviceHeight")
                            .and_then(Value::as_u64)
                            .unwrap_or(max_height as u64) as u32;
                        if cur_title.is_empty() {
                            cur_title = cur_url.clone();
                        }
                        let _ = ephemeral_tx.send(EventEnvelope {
                            seq: 0,
                            ts: Utc::now().timestamp_millis(),
                            session_id: Some(session_id.clone()),
                            event: Event::WebScreencastFrame {
                                tab_id: tab_id.clone(),
                                target_url: cur_url.clone(),
                                title: cur_title.clone(),
                                image_base64: data.to_owned(),
                                width,
                                height,
                            },
                        });
                    }
                }
            }
        }
    }
}

fn cdp_input_messages(ev: WebCdpInputEvent) -> Vec<(&'static str, Value)> {
    match ev {
        WebCdpInputEvent::Click { x, y, button } => {
            let btn = match button.as_str() {
                "right" => "right",
                "middle" => "middle",
                _ => "left",
            };
            vec![
                (
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": 1 }),
                ),
                (
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": 1 }),
                ),
            ]
        }
        WebCdpInputEvent::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => vec![(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": delta_x, "deltaY": delta_y }),
        )],
        WebCdpInputEvent::Key { key } => vec![
            (
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "key": key }),
            ),
            (
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key }),
            ),
        ],
        WebCdpInputEvent::Text { text } => {
            vec![("Input.insertText", json!({ "text": text }))]
        }
    }
}

struct ParsedLoopback {
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_loopback_http_url(raw: &str) -> Result<ParsedLoopback, WorkspaceError> {
    let trimmed = raw.trim();
    let normalized = if trimmed.starts_with("http://") {
        trimmed.to_owned()
    } else if trimmed.starts_with("localhost") || trimmed.starts_with("127.0.0.1") {
        format!("http://{trimmed}")
    } else {
        return Err(WorkspaceError::InvalidPath(
            "网页预览仅支持 Hub 本机 http://localhost:<端口> 或 http://127.0.0.1:<端口>".into(),
        ));
    };
    let rest = normalized
        .strip_prefix("http://")
        .ok_or_else(|| WorkspaceError::InvalidPath("仅支持 HTTP 本机地址".into()))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_owned()),
        None => (rest, "/".to_owned()),
    };
    let (host, port_str) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => (authority, "80"),
    };
    if host != "localhost" && host != "127.0.0.1" && host != "[::1]" {
        return Err(WorkspaceError::InvalidPath(
            "安全限制：仅允许访问 Hub 本机回环地址（localhost / 127.0.0.1）".into(),
        ));
    }
    let port = port_str
        .parse::<u16>()
        .map_err(|_| WorkspaceError::InvalidPath(format!("无效端口号: {port_str}")))?;
    Ok(ParsedLoopback {
        host: if host == "[::1]" {
            "::1".to_owned()
        } else {
            host.to_owned()
        },
        port,
        path_and_query,
    })
}

fn is_loopback_ws_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("ws://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

async fn loopback_http_get(
    host: &str,
    port: u16,
    path_and_query: &str,
) -> Result<(u16, String, Vec<u8>), WorkspaceError> {
    let connect_host = if host == "localhost" {
        "127.0.0.1"
    } else {
        host
    };
    let mut stream = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect((connect_host, port)))
        .await
        .map_err(|_| WorkspaceError::Io(format!("连接本机端口 {port} 超时")))?
        .map_err(|err| WorkspaceError::Io(format!("连接本机端口 {port} 失败: {err}")))?;

    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept-Encoding: identity\r\n\r\n"
    );
    tokio::time::timeout(HTTP_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| WorkspaceError::Io("发送本机 HTTP 请求超时".into()))?
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let mut raw = Vec::new();
    tokio::time::timeout(
        HTTP_TIMEOUT,
        (&mut stream)
            .take((MAX_HTTP_BODY_BYTES + 64 * 1024) as u64)
            .read_to_end(&mut raw),
    )
    .await
    .map_err(|_| WorkspaceError::Io("读取本机 HTTP 响应超时".into()))?
    .map_err(|err| WorkspaceError::Io(err.to_string()))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| WorkspaceError::Io("无效的 HTTP 响应头".into()))?;
    let header_text = String::from_utf8_lossy(&raw[..split]);
    let mut lines = header_text.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);
    let mut content_type = "text/plain; charset=utf-8".to_owned();
    let mut chunked = false;
    for (k, v) in lines.filter_map(|line| line.split_once(':')) {
        let val = v.trim();
        if k.trim().eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let mut body = if chunked {
        decode_chunked(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    body.truncate(MAX_HTTP_BODY_BYTES);
    Ok((status, content_type, body))
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_line = String::from_utf8_lossy(&data[..pos]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        data = &data[pos + 2..];
        if size == 0 || data.len() < size {
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
        if out.len() >= MAX_HTTP_BODY_BYTES {
            break;
        }
    }
    out
}

fn inject_base_tag(html: &str, base_href: &str) -> String {
    if html.to_ascii_lowercase().contains("<base ") {
        return html.to_owned();
    }
    let tag = format!("<base href=\"{base_href}\">");
    if let Some(pos) = html.to_ascii_lowercase().find("<head>") {
        let idx = pos + 6;
        return format!("{}{}{}", &html[..idx], tag, &html[idx..]);
    }
    format!("{tag}{html}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validator_blocks_non_loopback_hosts() {
        assert!(parse_loopback_http_url("http://127.0.0.1:3000/app").is_ok());
        assert!(parse_loopback_http_url("localhost:5173").is_ok());
        assert!(parse_loopback_http_url("http://169.254.169.254/latest").is_err());
        assert!(parse_loopback_http_url("http://example.com").is_err());
        assert!(is_loopback_ws_url("ws://127.0.0.1:9222/devtools/page/1"));
        assert!(!is_loopback_ws_url("ws://192.168.1.5:9222/devtools/page/1"));
    }
}
