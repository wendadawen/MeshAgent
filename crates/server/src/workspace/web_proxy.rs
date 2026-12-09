//! 按根会话隔离的本机薄 CDP 代理：让每个会话的 `@playwright/mcp` 共享宿主机 Chrome 登录态，
//! 同时在 CDP 协议层物理隔离标签页（绝不看见或抢占其他会话页面）并向 UI 实时推送标签页变更。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use uuid::Uuid;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;

const SYNTH_ID_BASE: u64 = 900_000_000;
const NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;

#[derive(Default)]
struct TokenBook {
    owner_to_token: HashMap<String, String>,
    token_to_owner: HashMap<String, String>,
}

/// Hub 托管的按根会话分片 CDP 代理（零外部依赖，仅监听本机回环）。
pub struct WebCdpProxy {
    addr: SocketAddr,
    web: WebPreviewManager,
    tokens: StdMutex<TokenBook>,
    shutdown: Arc<Notify>,
}

impl WebCdpProxy {
    pub async fn start(web: WebPreviewManager) -> Result<Arc<Self>, WorkspaceError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| WorkspaceError::Io(format!("绑定浏览器 CDP 代理端口失败: {err}")))?;
        let addr = listener
            .local_addr()
            .map_err(|err| WorkspaceError::Io(format!("读取浏览器 CDP 代理端口失败: {err}")))?;
        let proxy = Arc::new(Self {
            addr,
            web,
            tokens: StdMutex::new(TokenBook::default()),
            shutdown: Arc::new(Notify::new()),
        });

        let p = Arc::clone(&proxy);
        let stop = Arc::clone(&proxy.shutdown);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.notified() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let p2 = Arc::clone(&p);
                        tokio::spawn(async move {
                            handle_conn(p2, stream).await;
                        });
                    }
                }
            }
        });

        Ok(proxy)
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 为指定根会话签发或复用专属回环 `--cdp-endpoint` 地址。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let token = if let Some(tok) = book.owner_to_token.get(owner_id) {
            tok.clone()
        } else {
            let tok = Uuid::new_v4().simple().to_string();
            book.owner_to_token.insert(owner_id.to_owned(), tok.clone());
            book.token_to_owner.insert(tok.clone(), owner_id.to_owned());
            tok
        };
        format!("http://127.0.0.1:{}/{token}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（父会话与子会话复用同一 `owner_id`）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        let exe = std::env::current_exe().ok()?;
        let endpoint = self.endpoint_for_owner(owner_id);
        Some(ExternalMcpServer {
            name: "browser".to_owned(),
            command: exe.to_string_lossy().into_owned(),
            args: vec![
                "browser-mcp".to_owned(),
                "--data-dir".to_owned(),
                data_dir.to_string_lossy().into_owned(),
                "--cdp-endpoint".to_owned(),
                endpoint,
            ],
            env: Vec::new(),
        })
    }

    fn resolve_token(&self, token: &str) -> Option<String> {
        let book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        book.token_to_owner.get(token).cloned()
    }
}

async fn handle_conn(proxy: Arc<WebCdpProxy>, stream: TcpStream) {
    let mut peek_buf = [0u8; 2048];
    let n = match tokio::time::timeout(HTTP_READ_TIMEOUT, stream.peek(&mut peek_buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        _ => return,
    };
    let head = String::from_utf8_lossy(&peek_buf[..n]).to_ascii_lowercase();
    if head.contains("upgrade: websocket") {
        handle_ws(proxy, stream).await;
    } else {
        handle_http(proxy, stream).await;
    }
}

async fn handle_http(proxy: Arc<WebCdpProxy>, mut stream: TcpStream) {
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read_ok = tokio::time::timeout(HTTP_READ_TIMEOUT, async {
        while raw.len() < MAX_HTTP_REQ_BYTES {
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    })
    .await
    .is_ok();
    if !read_ok || raw.is_empty() {
        return;
    }
    let req_line = String::from_utf8_lossy(&raw)
        .lines()
        .next()
        .unwrap_or("")
        .to_owned();
    let path = req_line.split_whitespace().nth(1).unwrap_or("");
    let Some((token, rest)) = split_token_path(path) else {
        let _ = write_http_json(&mut stream, 404, &json!({ "error": "not found" })).await;
        return;
    };
    let Some(owner_id) = proxy.resolve_token(token) else {
        let _ = write_http_json(&mut stream, 403, &json!({ "error": "forbidden" })).await;
        return;
    };

    let rest = rest.trim_end_matches('/');
    match rest {
        "json/version" => {
            let info = match proxy.web.ensure_browser(Some(&owner_id)).await {
                Ok(v) => v,
                Err(err) => {
                    let _ = write_http_json(&mut stream, 502, &json!({ "error": err.to_string() }))
                        .await;
                    return;
                }
            };
            let mut ver = match proxy.web.browser_version_json(info.port).await {
                Ok(v) => v,
                Err(err) => {
                    let _ = write_http_json(&mut stream, 502, &json!({ "error": err.to_string() }))
                        .await;
                    return;
                }
            };
            if let Some(real_ws) = ver.get("webSocketDebuggerUrl").and_then(Value::as_str)
                && let Some(ws_path) = extract_ws_path(real_ws)
            {
                ver["webSocketDebuggerUrl"] = Value::String(format!(
                    "ws://127.0.0.1:{}/{token}{ws_path}",
                    proxy.addr.port()
                ));
            }
            let _ = write_http_json(&mut stream, 200, &ver).await;
        }
        "json/list" | "json" => {
            let info = match proxy.web.ensure_browser(Some(&owner_id)).await {
                Ok(v) => v,
                Err(err) => {
                    let _ = write_http_json(&mut stream, 502, &json!({ "error": err.to_string() }))
                        .await;
                    return;
                }
            };
            let list: Vec<Value> = info
                .targets
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "type": "page",
                        "title": t.title,
                        "url": t.url,
                        "webSocketDebuggerUrl": t.ws_url,
                    })
                })
                .collect();
            let _ = write_http_json(&mut stream, 200, &Value::Array(list)).await;
        }
        _ => {
            let _ = write_http_json(&mut stream, 404, &json!({ "error": "not found" })).await;
        }
    }
}

async fn handle_ws(proxy: Arc<WebCdpProxy>, stream: TcpStream) {
    let mut captured_path = String::new();
    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(16 * 1024 * 1024);
    ws_cfg.max_frame_size = Some(16 * 1024 * 1024);

    let accepted = tokio_tungstenite::accept_hdr_async_with_config(
        stream,
        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            captured_path = req.uri().path().to_owned();
            Ok(resp)
        },
        Some(ws_cfg),
    )
    .await;
    let Ok(client_ws) = accepted else {
        return;
    };
    let Some((token, _rest)) = split_token_path(&captured_path) else {
        return;
    };
    let Some(owner_id) = proxy.resolve_token(token) else {
        return;
    };

    let info = match proxy.web.ensure_browser(Some(&owner_id)).await {
        Ok(i) => i,
        Err(_) => return,
    };
    let real_ws = match proxy.web.browser_version_json(info.port).await {
        Ok(v) => match v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
            Some(u) => u.to_owned(),
            None => return,
        },
        Err(_) => return,
    };

    let Ok((up_ws, _)) =
        tokio_tungstenite::connect_async_with_config(&real_ws, Some(ws_cfg), false).await
    else {
        return;
    };

    run_filtered_relay(proxy.web.clone(), owner_id, client_ws, up_ws).await;
}

async fn run_filtered_relay(
    web: WebPreviewManager,
    owner_id: String,
    client_ws: tokio_tungstenite::WebSocketStream<TcpStream>,
    up_ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) {
    let (mut c_sink, mut c_stream) = client_ws.split();
    let (mut u_sink, mut u_stream) = up_ws.split();

    let mut attached_sessions: HashMap<String, String> = HashMap::new();
    let mut pending_creates: HashSet<u64> = HashSet::new();
    let mut pending_get_targets: HashSet<u64> = HashSet::new();
    let mut synth_id: u64 = SYNTH_ID_BASE;
    let mut last_info_notify: Option<Instant> = None;

    loop {
        tokio::select! {
            from_client = c_stream.next() => {
                let msg = match from_client {
                    Some(Ok(m)) => m,
                    _ => break,
                };
                match msg {
                    Message::Text(text) => {
                        let Ok(val) = serde_json::from_str::<Value>(&text) else {
                            if u_sink.send(Message::Text(text)).await.is_err() { break; }
                            continue;
                        };
                        let id = val.get("id").and_then(Value::as_u64);
                        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "Browser.close" => {
                                if let Some(mid) = id {
                                    let err = json!({
                                        "id": mid,
                                        "error": { "code": -32000, "message": "closing shared browser is not allowed" }
                                    });
                                    if c_sink.send(Message::Text(err.to_string().into())).await.is_err() {
                                        break;
                                    }
                                }
                                continue;
                            }
                            "Target.createTarget" => {
                                if let Some(mid) = id {
                                    pending_creates.insert(mid);
                                }
                            }
                            "Target.getTargets" => {
                                if let Some(mid) = id {
                                    pending_get_targets.insert(mid);
                                }
                            }
                            "Target.closeTarget" => {
                                let tid = val.pointer("/params/targetId").and_then(Value::as_str).unwrap_or("");
                                if !tid.is_empty() && web.proxy_owner_of(tid).await.as_deref() != Some(owner_id.as_str()) {
                                    if let Some(mid) = id {
                                        let err = json!({
                                            "id": mid,
                                            "error": { "code": -32000, "message": "target does not belong to this session" }
                                        });
                                        if c_sink.send(Message::Text(err.to_string().into())).await.is_err() {
                                            break;
                                        }
                                    }
                                    continue;
                                }
                                if !tid.is_empty() {
                                    web.proxy_remove_target(tid).await;
                                    web.notify_targets_changed(&owner_id, None);
                                }
                            }
                            "Target.attachToTarget" | "Target.activateTarget" => {
                                let tid = val.pointer("/params/targetId").and_then(Value::as_str).unwrap_or("");
                                let owner = if tid.is_empty() { None } else { web.proxy_owner_of(tid).await };
                                if owner.is_some() && owner.as_deref() != Some(owner_id.as_str()) {
                                    if let Some(mid) = id {
                                        let err = json!({
                                            "id": mid,
                                            "error": { "code": -32000, "message": "target does not belong to this session" }
                                        });
                                        if c_sink.send(Message::Text(err.to_string().into())).await.is_err() {
                                            break;
                                        }
                                    }
                                    continue;
                                }
                                if method == "Target.activateTarget" && owner.as_deref() == Some(owner_id.as_str()) {
                                    web.notify_targets_changed(&owner_id, Some(tid.to_owned()));
                                }
                            }
                            "Page.navigate" => {
                                if let Some(sid) = val.get("sessionId").and_then(Value::as_str)
                                    && let Some(tid) = attached_sessions.get(sid)
                                {
                                    web.notify_targets_changed(&owner_id, Some(tid.clone()));
                                }
                            }
                            _ => {}
                        }
                        if u_sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    other => {
                        if u_sink.send(other).await.is_err() { break; }
                    }
                }
            }
            from_up = u_stream.next() => {
                let msg = match from_up {
                    Some(Ok(m)) => m,
                    _ => break,
                };
                match msg {
                    Message::Text(text) => {
                        let Ok(mut val) = serde_json::from_str::<Value>(&text) else {
                            if c_sink.send(Message::Text(text)).await.is_err() { break; }
                            continue;
                        };
                        if let Some(mid) = val.get("id").and_then(Value::as_u64) {
                            if mid >= SYNTH_ID_BASE {
                                continue;
                            }
                            if pending_creates.remove(&mid)
                                && let Some(tid) = val.pointer("/result/targetId").and_then(Value::as_str)
                            {
                                web.proxy_register_target(tid, &owner_id).await;
                                web.notify_targets_changed(&owner_id, Some(tid.to_owned()));
                            }
                            if pending_get_targets.remove(&mid)
                                && let Some(arr) = val.pointer_mut("/result/targetInfos").and_then(Value::as_array_mut)
                            {
                                let mut kept = Vec::with_capacity(arr.len());
                                for item in arr.drain(..) {
                                    let is_page = item.get("type").and_then(Value::as_str) == Some("page");
                                    let tid = item.get("targetId").and_then(Value::as_str).unwrap_or("");
                                    if !is_page || web.proxy_owner_of(tid).await.as_deref() == Some(owner_id.as_str()) {
                                        kept.push(item);
                                    }
                                }
                                *arr = kept;
                                if c_sink.send(Message::Text(val.to_string().into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }

                        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                        match method {
                            "Target.attachedToTarget" => {
                                let ti = val.pointer("/params/targetInfo");
                                let sid = val.pointer("/params/sessionId").and_then(Value::as_str).unwrap_or("");
                                let ttype = ti.and_then(|v| v.get("type")).and_then(Value::as_str).unwrap_or("");
                                let tid = ti.and_then(|v| v.get("targetId")).and_then(Value::as_str).unwrap_or("");
                                let opener = ti.and_then(|v| v.get("openerId")).and_then(Value::as_str);
                                if ttype == "page" {
                                    let (owned, newly_claimed) = web
                                        .proxy_claim_page(tid, opener, &owner_id, !pending_creates.is_empty())
                                        .await;
                                    if !owned {
                                        let waiting = val
                                            .pointer("/params/waitingForDebugger")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        if waiting && !sid.is_empty() {
                                            let resume = json!({
                                                "id": synth_id,
                                                "sessionId": sid,
                                                "method": "Runtime.runIfWaitingForDebugger"
                                            });
                                            synth_id += 1;
                                            let _ = u_sink.send(Message::Text(resume.to_string().into())).await;
                                        }
                                        if !sid.is_empty() {
                                            let detach = json!({
                                                "id": synth_id,
                                                "method": "Target.detachFromTarget",
                                                "params": { "sessionId": sid }
                                            });
                                            synth_id += 1;
                                            let _ = u_sink.send(Message::Text(detach.to_string().into())).await;
                                        }
                                        continue;
                                    }
                                    if newly_claimed {
                                        web.notify_targets_changed(&owner_id, Some(tid.to_owned()));
                                    }
                                }
                                if !sid.is_empty() {
                                    attached_sessions.insert(sid.to_owned(), tid.to_owned());
                                }
                            }
                            "Target.targetCreated" | "Target.targetInfoChanged" | "Target.targetDestroyed" => {
                                let ti = val.pointer("/params/targetInfo");
                                let is_page = ti.and_then(|v| v.get("type")).and_then(Value::as_str) == Some("page");
                                let tid = ti
                                    .and_then(|v| v.get("targetId"))
                                    .or_else(|| val.pointer("/params/targetId"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let owner = web.proxy_owner_of(tid).await;
                                if (is_page || owner.is_some()) && owner.as_deref() != Some(owner_id.as_str()) {
                                    continue;
                                }
                                let is_destroyed = method == "Target.targetDestroyed";
                                if (is_page || is_destroyed)
                                    && owner.as_deref() == Some(owner_id.as_str())
                                {
                                    if is_destroyed && !tid.is_empty() {
                                        web.proxy_remove_target(tid).await;
                                    }
                                    let now = Instant::now();
                                    let allow = is_destroyed
                                        || last_info_notify.is_none_or(|t| now.duration_since(t) >= NOTIFY_DEBOUNCE);
                                    if allow {
                                        last_info_notify = Some(now);
                                        let active = (!is_destroyed).then(|| tid.to_owned());
                                        web.notify_targets_changed(&owner_id, active);
                                    }
                                }
                            }
                            "Target.detachedFromTarget" => {
                                let sid = val.pointer("/params/sessionId").and_then(Value::as_str).unwrap_or("");
                                if !sid.is_empty() && attached_sessions.remove(sid).is_none() {
                                    continue;
                                }
                            }
                            _ => {
                                if let Some(sid) = val.get("sessionId").and_then(Value::as_str)
                                    && !attached_sessions.contains_key(sid)
                                {
                                    continue;
                                }
                            }
                        }
                        if c_sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    other => {
                        if c_sink.send(other).await.is_err() { break; }
                    }
                }
            }
        }
    }
}

fn split_token_path(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.split('?').next().unwrap_or(raw).trim_start_matches('/');
    let (token, rest) = trimmed.split_once('/')?;
    if token.is_empty() {
        return None;
    }
    Some((token, rest))
}

fn extract_ws_path(ws_url: &str) -> Option<&str> {
    let after_scheme = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))?;
    let idx = after_scheme.find('/')?;
    Some(&after_scheme[idx..])
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Bad Gateway",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(test)]
#[path = "web_proxy_smoke.rs"]
mod smoke_tests;

#[cfg(test)]
mod tests {
    use super::{extract_ws_path, split_token_path};

    #[test]
    fn parses_proxy_token_and_browser_ws_path() {
        assert_eq!(
            split_token_path("/abc123/json/version/"),
            Some(("abc123", "json/version/"))
        );
        assert_eq!(
            split_token_path("/abc123/devtools/browser/uuid-1?foo=1"),
            Some(("abc123", "devtools/browser/uuid-1"))
        );
        assert_eq!(
            extract_ws_path("ws://127.0.0.1:9222/devtools/browser/uuid-1"),
            Some("/devtools/browser/uuid-1")
        );
    }
}
