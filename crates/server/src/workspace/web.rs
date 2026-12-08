//! 网页标签后端：Hub 宿主机真实 Chrome 浏览器实况（自动发现/按需拉起 + 多标签页 + CDP screencast 无锁共控）。
//!
//! 严格安全边界：CDP 调试端口严格限定本机回环；零内置浏览器内核，直接复用宿主机 Chrome 与标准外部 MCP 协同。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{
    CdpTargetInfo, Event, EventEnvelope, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    ManagedBrowser, cdp_close_tab, cdp_create_tab, discover_existing_cdp, launch_managed_browser,
    probe_cdp_port,
};
use crate::workspace::web_http::{
    HTTP_TIMEOUT, loopback_http_get, normalize_loopback_ws_url, validate_cdp_navigate_url,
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

/// 宿主机浏览器与 CDP 实况推流管理器。
#[derive(Clone)]
pub struct WebPreviewManager {
    data_dir: PathBuf,
    browser: Arc<Mutex<Option<ManagedBrowser>>>,
    cdp_tabs: Arc<Mutex<HashMap<String, CdpSessionHandle>>>,
    next_gen: Arc<AtomicU64>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl WebPreviewManager {
    pub fn new(data_dir: PathBuf, ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            data_dir,
            browser: Arc::new(Mutex::new(None)),
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            next_gen: Arc::new(AtomicU64::new(1)),
            ephemeral_tx,
        }
    }

    /// 确保宿主机 Chrome 实况浏览器就绪：优先复用已运行实例，否则按需拉起带持久登录目录的本机 Chrome。
    pub async fn ensure_browser(&self) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut guard = self.browser.lock().await;
        let (port, browser_name, managed) = if let Some(b) = guard.as_mut()
            && b.is_running()
            && let Some(name) = probe_cdp_port(b.port).await
        {
            (b.port, name, true)
        } else {
            if let Some(mut stale) = guard.take() {
                stale.shutdown().await;
            }
            if let Some((port, name)) = discover_existing_cdp().await {
                (port, name, false)
            } else {
                let launched = launch_managed_browser(&self.data_dir).await?;
                let info = (launched.port, launched.name.clone(), true);
                *guard = Some(launched);
                info
            }
        };
        drop(guard);

        let mut targets = self.cdp_targets(port).await?;
        if targets.is_empty() {
            let created = self.cdp_new_tab(port, None).await?;
            targets.push(created);
        }
        Ok(WebBrowserInfo {
            port,
            cdp_url: format!("http://127.0.0.1:{port}"),
            browser_name,
            managed,
            targets,
        })
    }

    /// 在宿主机浏览器中新建标签页并返回可附着目标。
    pub async fn cdp_new_tab(
        &self,
        port: u16,
        url: Option<&str>,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let item = cdp_create_tab(port, url).await?;
        parse_cdp_target(&item)
            .ok_or_else(|| WorkspaceError::Io("新建标签页未返回有效的 CDP 调试地址".into()))
    }

    /// 关闭宿主机浏览器中的指定标签页。
    pub async fn cdp_close_tab(&self, port: u16, target_id: &str) -> Result<(), WorkspaceError> {
        cdp_close_tab(port, target_id).await
    }

    /// Hub 退出时优雅关闭由 MeshAgent 托管拉起的浏览器子进程。
    pub async fn shutdown_all(&self) {
        let handles: Vec<CdpSessionHandle> = {
            let mut map = self.cdp_tabs.lock().await;
            map.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            let _ = h.ctrl_tx.send(CdpControl::Detach).await;
        }
        if let Some(mut b) = self.browser.lock().await.take() {
            b.shutdown().await;
        }
    }

    /// 查询 Hub 本机 CDP 调试端口上的可附着浏览器页面列表。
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
        Ok(list.iter().filter_map(parse_cdp_target).collect())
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

    let init_shot_id = next_id + 2;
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
        // 静态页或 about:blank 刚附着时 screencast 不会立即出帧，补发一次首帧截图确保秒开显示。
        send_cmd(
            init_shot_id,
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": 65 }),
        ),
    ];
    next_id += 3;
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
                            WebCdpNavAction::Forward => (
                                "Runtime.evaluate",
                                json!({ "expression": "history.forward()" }),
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
                if val.get("id").and_then(Value::as_u64) == Some(init_shot_id) {
                    if let Some(data) = val.pointer("/result/data").and_then(Value::as_str)
                        && data.len() <= MAX_CDP_FRAME_BYTES
                    {
                        let _ = ephemeral_tx.send(EventEnvelope {
                            seq: 0,
                            ts: Utc::now().timestamp_millis(),
                            session_id: Some(session_id.clone()),
                            event: Event::WebScreencastFrame {
                                tab_id: tab_id.clone(),
                                target_url: cur_url.clone(),
                                title: cur_title.clone(),
                                image_base64: data.to_owned(),
                                width: max_width,
                                height: max_height,
                            },
                        });
                    }
                    continue;
                }
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "Page.frameNavigated" {
                    let is_subframe = val
                        .pointer("/params/frame/parentId")
                        .and_then(Value::as_str)
                        .is_some();
                    if !is_subframe
                        && let Some(u) = val.pointer("/params/frame/url").and_then(Value::as_str)
                    {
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
        WebCdpInputEvent::Key { key } => {
            let (code, vk, text) = map_cdp_key(&key);
            let mut down = json!({
                "type": "keyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            });
            if let Some(t) = text {
                down["text"] = Value::String(t.to_owned());
            }
            vec![
                ("Input.dispatchKeyEvent", down),
                (
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "keyUp",
                        "key": key,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                    }),
                ),
            ]
        }
        WebCdpInputEvent::Text { text } => vec![("Input.insertText", json!({ "text": text }))],
    }
}

fn map_cdp_key(key: &str) -> (&str, u32, Option<&str>) {
    match key {
        "Enter" => ("Enter", 13, Some("\r")),
        "Backspace" => ("Backspace", 8, None),
        "Tab" => ("Tab", 9, Some("\t")),
        "Escape" => ("Escape", 27, None),
        "ArrowUp" => ("ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", 39, None),
        "Delete" => ("Delete", 46, None),
        _ => (key, 0, None),
    }
}

fn parse_cdp_target(item: &Value) -> Option<CdpTargetInfo> {
    if item.get("type").and_then(Value::as_str).unwrap_or("") != "page" {
        return None;
    }
    let id = item.get("id").and_then(Value::as_str)?;
    let raw_ws = item.get("webSocketDebuggerUrl").and_then(Value::as_str)?;
    let ws_url = normalize_loopback_ws_url(raw_ws).ok()?;
    Some(CdpTargetInfo {
        id: id.to_owned(),
        title: item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("新标签页")
            .to_owned(),
        url: item
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        ws_url,
    })
}
