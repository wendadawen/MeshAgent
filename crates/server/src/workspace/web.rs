//! 第 5 期网页标签后端：本机 loopback 开发端口 HTTP 代理 + 本机 CDP 调试端口 screencast 实况桥接。
//!
//! 严格安全边界：仅允许访问 `127.0.0.1` / `localhost` / `[::1]`，杜绝 SSRF；零内置浏览器依赖，保持核心纯净。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{
    CdpTargetInfo, Event, EventEnvelope, WebCdpInputEvent, WebCdpNavAction, WebProxyResponse,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, inject_base_tag, loopback_http_get, normalize_loopback_ws_url,
    parse_loopback_http_url, validate_cdp_navigate_url,
};

const MAX_CDP_PER_SESSION: usize = 4;
const MAX_CDP_GLOBAL: usize = 16;
const MAX_CDP_FRAME_BYTES: usize = 2 * 1024 * 1024;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);

enum CdpControl {
    Input(WebCdpInputEvent),
    Navigate(WebCdpNavAction),
    Detach,
}

struct CdpSessionHandle {
    generation: u64,
    session_id: String,
    ctrl_tx: mpsc::Sender<CdpControl>,
}

/// 网页代理与 CDP 推流桥接管理器。
#[derive(Clone)]
pub struct WebPreviewManager {
    cdp_tabs: Arc<Mutex<HashMap<String, CdpSessionHandle>>>,
    next_gen: Arc<AtomicU64>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl WebPreviewManager {
    pub fn new(ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            next_gen: Arc::new(AtomicU64::new(1)),
            ephemeral_tx,
        }
    }

    /// 经 Hub 抓取本机 loopback HTTP 开发服务页面（手机与桌面端共用）。
    pub async fn proxy_fetch(&self, raw_url: &str) -> Result<WebProxyResponse, WorkspaceError> {
        let parsed = parse_loopback_http_url(raw_url)?;
        let (status, content_type, body_bytes) = loopback_http_get(
            &parsed.connect_host,
            &parsed.display_host,
            parsed.port,
            &parsed.path_and_query,
        )
        .await?;
        let is_text = content_type.starts_with("text/")
            || content_type.contains("json")
            || content_type.contains("xml")
            || content_type.contains("javascript")
            || content_type.contains("svg");
        let final_url = format!(
            "http://{}:{}{}",
            parsed.display_host, parsed.port, parsed.path_and_query
        );
        if is_text {
            let mut text = String::from_utf8_lossy(&body_bytes).into_owned();
            if content_type.contains("html") {
                let base_href = format!("http://{}:{}/", parsed.display_host, parsed.port);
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
        let (status, _, bytes) =
            loopback_http_get("127.0.0.1", "127.0.0.1", port, "/json/list").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP 端口 {port} 返回状态码 {status}"
            )));
        }
        let list: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
        let mut out = Vec::new();
        for item in list {
            if item.get("type").and_then(Value::as_str).unwrap_or("") != "page" {
                continue;
            }
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(raw_ws) = item.get("webSocketDebuggerUrl").and_then(Value::as_str) else {
                continue;
            };
            let Ok(ws_url) = normalize_loopback_ws_url(raw_ws) else {
                continue;
            };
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
                ws_url,
            });
        }
        Ok(out)
    }

    /// 附着指定 CDP 页面并开启按需 JPEG screencast 推流（带代际防竞争清理与全局上限）。
    pub async fn cdp_attach(
        &self,
        session_id: &str,
        tab_id: &str,
        ws_url: &str,
        max_width: u32,
        max_height: u32,
    ) -> Result<(), WorkspaceError> {
        let safe_ws = normalize_loopback_ws_url(ws_url)?;
        self.cdp_detach(tab_id).await;

        {
            let map = self.cdp_tabs.lock().await;
            if map.len() >= MAX_CDP_GLOBAL {
                return Err(WorkspaceError::Io(format!(
                    "Hub 最多同时附着 {MAX_CDP_GLOBAL} 个浏览器实况流"
                )));
            }
            let per_sess = map.values().filter(|h| h.session_id == session_id).count();
            if per_sess >= MAX_CDP_PER_SESSION {
                return Err(WorkspaceError::Io(format!(
                    "单个会话最多同时附着 {MAX_CDP_PER_SESSION} 个浏览器实况流"
                )));
            }
        }

        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(4 * 1024 * 1024);
        ws_cfg.max_frame_size = Some(4 * 1024 * 1024);
        let (ws_stream, _) = tokio::time::timeout(
            HTTP_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(&safe_ws, Some(ws_cfg), false),
        )
        .await
        .map_err(|_| WorkspaceError::Io("连接 CDP WebSocket 超时".into()))?
        .map_err(|err| WorkspaceError::Io(format!("连接 CDP WebSocket 失败: {err}")))?;

        let (ctrl_tx, ctrl_rx) = mpsc::channel(64);
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.cdp_tabs.lock().await;
            if let Some(prev) = map.insert(
                tab_id.to_owned(),
                CdpSessionHandle {
                    generation,
                    session_id: session_id.to_owned(),
                    ctrl_tx,
                },
            ) {
                let _ = prev.ctrl_tx.try_send(CdpControl::Detach);
            }
        }

        let tabs = Arc::clone(&self.cdp_tabs);
        let ephemeral_tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        let tid = tab_id.to_owned();
        let w = max_width.clamp(320, 1920);
        let h = max_height.clamp(240, 1280);

        tokio::spawn(async move {
            run_cdp_loop(ws_stream, ctrl_rx, ephemeral_tx, sid, tid.clone(), w, h).await;
            let mut map = tabs.lock().await;
            if map.get(&tid).is_some_and(|h| h.generation == generation) {
                map.remove(&tid);
            }
        });
        Ok(())
    }

    pub async fn cdp_detach(&self, tab_id: &str) {
        if let Some(handle) = self.cdp_tabs.lock().await.remove(tab_id) {
            let _ = handle.ctrl_tx.try_send(CdpControl::Detach);
        }
    }

    pub async fn cdp_input(
        &self,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        let tx = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| h.ctrl_tx.clone())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        tx.try_send(CdpControl::Input(input))
            .map_err(|_| WorkspaceError::Io("CDP 输入队列繁忙或已断开".into()))
    }

    pub async fn cdp_navigate(
        &self,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        let action = match action {
            WebCdpNavAction::Goto { url } => WebCdpNavAction::Goto {
                url: validate_cdp_navigate_url(&url)?,
            },
            other => other,
        };
        let tx = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| h.ctrl_tx.clone())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        tx.try_send(CdpControl::Navigate(action))
            .map_err(|_| WorkspaceError::Io("CDP 导航队列繁忙或已断开".into()))
    }

    pub async fn detach_for_session(&self, session_id: &str) {
        let mut map = self.cdp_tabs.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, v)| v.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            if let Some(handle) = map.remove(&id) {
                let _ = handle.ctrl_tx.try_send(CdpControl::Detach);
            }
        }
    }

    pub async fn shutdown_all(&self) {
        let mut map = self.cdp_tabs.lock().await;
        for (_, handle) in map.drain() {
            let _ = handle.ctrl_tx.try_send(CdpControl::Detach);
        }
    }
}

async fn send_ws_timed<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    msg: Message,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn run_cdp_loop<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut ctrl_rx: mpsc::Receiver<CdpControl>,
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
                "everyNthFrame": 1
            }),
        ),
    ];
    next_id += 2;
    for msg in init_msgs {
        if !send_ws_timed(&mut sink, msg).await {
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
                        let _ = send_ws_timed(&mut sink, send_cmd(next_id, "Page.stopScreencast", json!({}))).await;
                        break;
                    }
                    Some(CdpControl::Input(ev)) => {
                        for (method, params) in cdp_input_messages(ev) {
                            let msg = send_cmd(next_id, method, params);
                            next_id += 1;
                            if !send_ws_timed(&mut sink, msg).await {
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
                        if !send_ws_timed(&mut sink, msg).await {
                            return;
                        }
                    }
                }
            }
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(payload))) => {
                        if !send_ws_timed(&mut sink, Message::Pong(payload)).await {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => break,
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
                    if !send_ws_timed(&mut sink, ack).await {
                        break;
                    }
                    if let Some(data) = params.get("data").and_then(Value::as_str)
                        && data.len() <= MAX_CDP_FRAME_BYTES
                    {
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
        WebCdpInputEvent::Text { text } => vec![("Input.insertText", json!({ "text": text }))],
    }
}
