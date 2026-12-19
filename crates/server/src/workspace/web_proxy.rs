//! 极简回环 CDP 代理：复用常量时间令牌簿与并发连接上限，按需拉起 Hub 托管隔离 Chrome，
//! 支持按会话即时踢断吊销连接、严格人机控制权锁拦截、AI 光标精确归属与新建标签配额纳管。

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};

use crate::workspace::loopback_mcp::{TokenBook, arm_shutdown};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::{
    extract_agent_pointer, human_lock_error_response, is_cdp_write_method,
};
use crate::workspace::web_stream::send_ws_timed;

#[path = "web_proxy_handshake.rs"]
mod handshake;
use handshake::{PrefixedStream, accept_loop, handle_conn};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_TRACKED_CDP_SESSIONS: usize = 256;
const MAX_PENDING_CREATE_IDS: usize = 64;

/// Hub 托管的回环 CDP 代理（仅监听本机回环、按需唤醒浏览器、透明双向转发）。
pub struct WebCdpProxy {
    addr: SocketAddr,
    web: WebPreviewManager,
    /// 复用 `loopback_mcp::TokenBook` 常量时间比对，元数据为按 `owner_id` 隔离的吊销通知通道。
    tokens: StdMutex<TokenBook<watch::Sender<bool>>>,
    shutdown: Arc<Notify>,
}

impl WebCdpProxy {
    pub async fn start(web: WebPreviewManager) -> Result<Arc<Self>, WorkspaceError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| WorkspaceError::Io(format!("绑定浏览器 CDP 代理端口失败: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| WorkspaceError::Io(format!("读取浏览器 CDP 代理端口失败: {e}")))?;
        let shutdown = Arc::new(Notify::new());
        let proxy = Arc::new(Self {
            addr,
            web,
            tokens: StdMutex::default(),
            shutdown: Arc::clone(&shutdown),
        });
        let p = Arc::clone(&proxy);
        let stop = arm_shutdown(&shutdown);
        let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
        tokio::spawn(async move {
            let (running, _) = watch::channel(());
            accept_loop(
                stop,
                || listener.accept(),
                |(stream, _)| {
                    let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else {
                        drop(stream);
                        return;
                    };
                    let conn = handle_conn(Arc::clone(&p), stream);
                    let mut stop = running.subscribe();
                    tokio::spawn(async move {
                        let _permit = permit;
                        tokio::select! { _ = stop.changed() => {}, _ = conn => {} }
                    });
                },
            )
            .await;
        });
        Ok(proxy)
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 为指定会话签发或复用回环 `--cdp-endpoint` 地址。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let tok = book.ensure_in_memory_with(owner_id, || watch::channel(false).0);
        format!("http://127.0.0.1:{}/{tok}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（父子会话共享令牌）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let data = data_dir.to_string_lossy();
        let ep = self.endpoint_for_owner(owner_id);
        let args = ["browser-mcp", "--data-dir", &data, "--cdp-endpoint", &ep]
            .map(str::to_owned)
            .into();
        Some(ExternalMcpServer {
            name: "browser".into(),
            command,
            args,
            env: Vec::new(),
        })
    }

    /// 归档根会话时吊销其 CDP 代理令牌并即时踢断该会话全部活跃 WebSocket 连接。
    pub fn revoke_owner(&self, owner_id: &str) {
        let cancel = self
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoke_returning_meta(owner_id);
        if let Some(tx) = cancel {
            tx.send_replace(true);
        }
    }

    fn resolve_token(&self, token: &str) -> Option<(String, watch::Receiver<bool>)> {
        let book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        book.resolve(token)
            .map(|(owner, tx)| (owner.to_owned(), tx.subscribe()))
    }
}

async fn handle_http(proxy: Arc<WebCdpProxy>, mut stream: TcpStream, req: &str) {
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("");
    let (code, payload) = match split_token_path(path).filter(|(_, r)| {
        matches!(
            r.trim_end_matches('/'),
            "json/version" | "json/list" | "json"
        )
    }) {
        None => (404, json!({"error": "not found"})),
        Some((token, rest)) => match proxy.resolve_token(token) {
            None => (403, json!({"error": "forbidden"})),
            Some(_) => match proxy.web.ensure_browser().await {
                Err(e) => (502, json!({"error": e.to_string()})),
                Ok(info) if rest.trim_end_matches('/') == "json/version" => {
                    match proxy.web.browser_version_json(info.port).await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok(mut ver) => {
                            if let Some(p) = ver
                                .get("webSocketDebuggerUrl")
                                .and_then(Value::as_str)
                                .and_then(extract_ws_path)
                            {
                                ver["webSocketDebuggerUrl"] = Value::String(format!(
                                    "ws://127.0.0.1:{}/{token}{p}",
                                    proxy.addr.port()
                                ));
                            }
                            (200, ver)
                        }
                    }
                }
                Ok(info) => (
                    200,
                    Value::Array(
                        info.targets
                            .into_iter()
                            .map(|t| {
                                let ws_url = extract_ws_path(&t.ws_url)
                                    .map(|p| {
                                        format!("ws://127.0.0.1:{}/{token}{p}", proxy.addr.port())
                                    })
                                    .unwrap_or_default();
                                json!({
                                    "id": t.id,
                                    "type": "page",
                                    "title": t.title,
                                    "url": t.url,
                                    "webSocketDebuggerUrl": ws_url
                                })
                            })
                            .collect(),
                    ),
                ),
            },
        },
    };
    let _ = timeout(WRITE_TIMEOUT, write_http_json(&mut stream, code, &payload)).await;
}

async fn handle_ws(proxy: Arc<WebCdpProxy>, stream: PrefixedStream) {
    let mut target_info: Option<(String, watch::Receiver<bool>, String)> = None;
    let mut cfg = WebSocketConfig::default();
    // tokio-tungstenite 默认不启用 permessage-deflate，避免对已压缩 JPEG/WebP 帧做无效二次压缩膨胀。
    cfg.max_message_size = Some(16 << 20);
    cfg.max_frame_size = Some(16 << 20);
    let accept = tokio_tungstenite::accept_hdr_async_with_config(
        stream,
        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            let path = req.uri().path();
            let Some((token, rest)) = split_token_path(path) else {
                return Err(ws_err(StatusCode::NOT_FOUND, "not found"));
            };
            let rest = rest.trim_end_matches('/');
            if !rest.starts_with("devtools/browser/") && !rest.starts_with("devtools/page/") {
                return Err(ws_err(StatusCode::NOT_FOUND, "unsupported cdp path"));
            }
            let Some((owner_id, revoked_rx)) = proxy.resolve_token(token) else {
                return Err(ws_err(StatusCode::FORBIDDEN, "forbidden"));
            };
            target_info = Some((owner_id, revoked_rx, rest.to_owned()));
            Ok(resp)
        },
        Some(cfg),
    )
    .await;
    let (Ok(client_ws), Some((owner_id, mut revoked_rx, rest))) = (accept, target_info) else {
        return;
    };
    if *revoked_rx.borrow() {
        return;
    }
    let Ok(info) = proxy.web.ensure_browser().await else {
        return;
    };
    let page_target_id = rest.strip_prefix("devtools/page/").unwrap_or("").to_owned();
    let up_url = format!("ws://127.0.0.1:{}/{rest}", info.port);
    let Ok(Ok((up_ws, _))) = timeout(
        WRITE_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(up_url, Some(cfg), false),
    )
    .await
    else {
        return;
    };

    let (mut c_sink, mut c_rx) = client_ws.split();
    let (mut u_sink, mut u_rx) = up_ws.split();
    let mut last_pointer_at: Option<tokio::time::Instant> = None;
    let mut session_targets: HashMap<String, String> = HashMap::new();
    let mut pending_create_ids: HashSet<u64> = HashSet::new();
    loop {
        tokio::select! {
            biased;
            _ = wait_revoked(&mut revoked_rx) => {
                let _ = send_ws_timed(&mut c_sink, Message::Close(None)).await;
                break;
            }
            msg = c_rx.next() => match msg {
                Some(Ok(m)) => {
                    proxy.web.touch_activity();
                    let closing = matches!(m, Message::Close(_));
                    if let Message::Text(ref txt) = m
                        && let Ok(val) = serde_json::from_str::<Value>(txt)
                        && let Some(method) = val.get("method").and_then(Value::as_str)
                    {
                        let target_id = resolve_cdp_target_id(&val, &session_targets, &page_target_id);
                        if should_block_for_human_lock(&proxy.web, &owner_id, method, target_id).await {
                            let err = human_lock_error_response(val.get("id"), val.get("sessionId"));
                            if !send_ws_timed(&mut c_sink, Message::Text(err.to_string().into())).await {
                                break;
                            }
                            continue;
                        }
                        if method == "Target.createTarget" {
                            proxy.web.enforce_ai_tab_quota(&owner_id).await;
                            if let Some(req_id) = val.get("id").and_then(Value::as_u64) {
                                if pending_create_ids.len() >= MAX_PENDING_CREATE_IDS {
                                    pending_create_ids.clear();
                                }
                                pending_create_ids.insert(req_id);
                            }
                        }
                        if let Some(params) = val.get("params")
                            && let Some((x, y, action)) = extract_agent_pointer(method, params)
                        {
                            let now = tokio::time::Instant::now();
                            let throttle = matches!(action, mesh_protocol::WebPointerAction::Move)
                                && last_pointer_at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(80));
                            if !throttle {
                                last_pointer_at = Some(now);
                                proxy.web.notify_agent_pointer(&owner_id, target_id, x, y, action);
                            }
                        }
                    }
                    if !send_ws_timed(&mut u_sink, m).await || closing {
                        break;
                    }
                }
                _ => break,
            },
            msg = u_rx.next() => match msg {
                Some(Ok(m)) => {
                    if let Message::Text(ref txt) = m
                        && let Ok(val) = serde_json::from_str::<Value>(txt)
                    {
                        track_upstream_cdp_events(
                            &proxy.web,
                            &owner_id,
                            &val,
                            &mut session_targets,
                            &mut pending_create_ids,
                        )
                        .await;
                    }
                    let closing = matches!(m, Message::Close(_));
                    if !send_ws_timed(&mut c_sink, m).await || closing {
                        break;
                    }
                }
                _ => break,
            },
        }
    }
}

fn resolve_cdp_target_id<'a>(
    val: &'a Value,
    session_targets: &'a HashMap<String, String>,
    page_target_id: &'a str,
) -> &'a str {
    if let Some(sid) = val.get("sessionId").and_then(Value::as_str)
        && let Some(tid) = session_targets.get(sid)
    {
        return tid.as_str();
    }
    if let Some(tid) = val.pointer("/params/targetId").and_then(Value::as_str)
        && !tid.is_empty()
    {
        return tid;
    }
    page_target_id
}

async fn should_block_for_human_lock(
    web: &WebPreviewManager,
    owner_id: &str,
    method: &str,
    target_id: &str,
) -> bool {
    if !is_cdp_write_method(method) {
        return false;
    }
    if web.is_human_locked(owner_id) {
        return true;
    }
    if !web.has_any_human_lock() {
        return false;
    }
    // 任意会话持有人机锁时，跨会话禁止关闭浏览器或向无明确目标的全局写域下发指令。
    if method == "Browser.close" || (target_id.is_empty() && method != "Target.createTarget") {
        return true;
    }
    if !target_id.is_empty() && web.is_target_human_locked(target_id).await {
        return true;
    }
    false
}

async fn track_upstream_cdp_events(
    web: &WebPreviewManager,
    owner_id: &str,
    val: &Value,
    session_targets: &mut HashMap<String, String>,
    pending_create_ids: &mut HashSet<u64>,
) {
    if let Some(id) = val.get("id").and_then(Value::as_u64)
        && pending_create_ids.remove(&id)
        && let Some(tid) = val.pointer("/result/targetId").and_then(Value::as_str)
        && !tid.is_empty()
    {
        web.record_ai_tab_owner(tid, owner_id).await;
    }
    let Some(method) = val.get("method").and_then(Value::as_str) else {
        return;
    };
    match method {
        "Target.attachedToTarget" => {
            if let Some(sid) = val.pointer("/params/sessionId").and_then(Value::as_str)
                && let Some(tid) = val
                    .pointer("/params/targetInfo/targetId")
                    .and_then(Value::as_str)
                && !sid.is_empty()
                && !tid.is_empty()
            {
                if session_targets.len() >= MAX_TRACKED_CDP_SESSIONS {
                    session_targets.clear();
                }
                session_targets.insert(sid.to_owned(), tid.to_owned());
            }
        }
        "Target.detachedFromTarget" => {
            if let Some(sid) = val.pointer("/params/sessionId").and_then(Value::as_str) {
                session_targets.remove(sid);
            }
        }
        _ => {}
    }
}

async fn wait_revoked(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&revoked| revoked).await;
}

fn ws_err(status: StatusCode, msg: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(msg.to_owned()));
    *resp.status_mut() = status;
    resp
}

fn split_token_path(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.split('?').next()?.trim_start_matches('/');
    let (token, rest) = trimmed.split_once('/')?;
    (!token.is_empty() && !rest.is_empty()).then_some((token, rest))
}

fn extract_ws_path(ws_url: &str) -> Option<&str> {
    let idx = ws_url.find("/devtools/")?;
    Some(&ws_url[idx..])
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Bad Gateway",
    };
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        json.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&json).await?;
    stream.shutdown().await
}
