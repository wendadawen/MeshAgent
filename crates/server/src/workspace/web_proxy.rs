//! 极简回环 CDP 代理：带令牌校验并按需拉起 Hub 托管隔离 Chrome，透明透传 `@playwright/mcp` 流量并刷新活跃时间。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};
use uuid::Uuid;

use crate::workspace::loopback_mcp::arm_shutdown;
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

#[derive(Default)]
struct TokenBook(HashMap<String, String>, HashMap<String, String>);

/// Hub 托管的回环 CDP 代理（仅监听本机回环、按需唤醒浏览器、透明双向转发）。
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
        tokio::spawn(async move {
            let (running, _) = watch::channel(());
            accept_loop(
                stop,
                || listener.accept(),
                |(stream, _)| {
                    let conn = handle_conn(Arc::clone(&p), stream);
                    let mut stop = running.subscribe();
                    tokio::spawn(async move {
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
        let tok = book.0.get(owner_id).cloned().unwrap_or_else(|| {
            let tok = Uuid::new_v4().simple().to_string();
            book.0.insert(owner_id.to_owned(), tok.clone());
            book.1.insert(tok.clone(), owner_id.to_owned());
            tok
        });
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

    /// 归档根会话时吊销其 CDP 代理令牌，防止令牌表无限增长。
    pub fn revoke_owner(&self, owner_id: &str) {
        let mut book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tok) = book.0.remove(owner_id) {
            book.1.remove(&tok);
        }
    }

    fn resolve_token(&self, token: &str) -> Option<String> {
        let book = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        book.1.get(token).cloned()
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
    let mut target_info: Option<(String, String)> = None;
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
            let Some(owner_id) = proxy.resolve_token(token) else {
                return Err(ws_err(StatusCode::FORBIDDEN, "forbidden"));
            };
            target_info = Some((owner_id, rest.to_owned()));
            Ok(resp)
        },
        Some(cfg),
    )
    .await;
    let (Ok(client_ws), Some((owner_id, rest))) = (accept, target_info) else {
        return;
    };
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
    loop {
        tokio::select! {
            msg = c_rx.next() => match msg {
                Some(Ok(m)) => {
                    proxy.web.touch_activity();
                    let closing = matches!(m, Message::Close(_));
                    if let Message::Text(ref txt) = m
                        && let Ok(val) = serde_json::from_str::<Value>(txt)
                        && let Some(method) = val.get("method").and_then(Value::as_str)
                    {
                        if proxy.web.is_human_locked(&owner_id) && is_cdp_write_method(method) {
                            let err = human_lock_error_response(val.get("id"), val.get("sessionId"));
                            if !send_ws_timed(&mut c_sink, Message::Text(err.to_string().into())).await {
                                break;
                            }
                            continue;
                        }
                        if let Some(params) = val.get("params")
                            && let Some((x, y, action)) = extract_agent_pointer(method, params)
                        {
                            let now = tokio::time::Instant::now();
                            let throttle = matches!(action, mesh_protocol::WebPointerAction::Move)
                                && last_pointer_at.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(80));
                            if !throttle {
                                last_pointer_at = Some(now);
                                proxy.web.notify_agent_pointer(&owner_id, &page_target_id, x, y, action);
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
