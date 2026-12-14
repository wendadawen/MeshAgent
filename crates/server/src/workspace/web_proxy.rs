//! 按根会话隔离的本机薄 CDP 代理：让每个会话的 `@playwright/mcp` 共享宿主机 Chrome 登录态，
//! 同时在 CDP 协议层物理隔离标签页（绝不看见或抢占其他会话页面）并向 UI 实时推送标签页变更。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};
use uuid::Uuid;

use crate::workspace::loopback_mcp::arm_shutdown;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;

#[path = "web_proxy_handshake.rs"]
mod handshake;
#[path = "web_proxy_relay.rs"]
mod relay;
use handshake::{PrefixedStream, accept_loop, handle_conn};
use relay::{fstr, run_filtered_relay};

const SYNTH_ID_BASE: u64 = 900_000_000;
const MAX_DEFERRED_EVENTS: usize = 256;
const NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;
const ERR_NOT_OWNED: &str = "target does not belong to this session";
const ERR_CLOSE: &str = "closing shared browser is not allowed";

#[derive(Default)]
struct TokenBook(HashMap<String, String>, HashMap<String, String>);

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
            // 接入循环退出后关闭发送端，同时取消所有握手、在途写入与存量转发。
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

    /// 为指定根会话签发或复用专属回环 `--cdp-endpoint` 地址。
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

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（父会话与子会话复用同一 `owner_id`）。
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

    /// 归档根会话时吊销其 CDP 代理令牌，防止令牌表无限增长或归档后继续接入。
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
    let (code, payload) = match split_token_path(path)
        .filter(|(_, r)| matches!(r.trim_end_matches('/'), "json/version" | "json/list" | "json"))
    {
        None => (404, json!({"error": "not found"})),
        Some((token, rest)) => match proxy.resolve_token(token) {
            None => (403, json!({"error": "forbidden"})),
            Some(owner_id) => match proxy.web.ensure_browser(&owner_id).await {
                Err(e) => (502, json!({"error": e.to_string()})),
                Ok(info) if rest.trim_end_matches('/') == "json/version" => {
                    match proxy.web.browser_version_json(info.port).await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok(mut ver) => {
                            if let Some(p) = fstr(Some(&ver), "webSocketDebuggerUrl").and_then(extract_ws_path) {
                                ver["webSocketDebuggerUrl"] = Value::String(format!("ws://127.0.0.1:{}/{token}{p}", proxy.addr.port()));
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
                                // 统一重写为代理回环地址，严禁向客户端泄露原生 Chrome 调试端口。
                                let ws_url = extract_ws_path(&t.ws_url)
                                    .map(|p| format!("ws://127.0.0.1:{}/{token}{p}", proxy.addr.port()))
                                    .unwrap_or_default();
                                json!({"id": t.id, "type": "page", "title": t.title, "url": t.url, "webSocketDebuggerUrl": ws_url})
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
    let mut auth: Option<(String, String)> = None;
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(16 << 20);
    cfg.max_frame_size = Some(16 << 20);
    // 在 101 升级之前完成令牌与路径校验，防止未授权请求建立 WebSocket 会话。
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
            auth = Some((owner_id, format!("/{rest}")));
            Ok(resp)
        },
        Some(cfg),
    );
    let Ok(Ok(client_ws)) = timeout(HTTP_READ_TIMEOUT, accept).await else {
        return;
    };
    let Some((owner_id, suffix)) = auth else {
        return;
    };
    let Ok(info) = proxy.web.ensure_browser(&owner_id).await else {
        return;
    };
    let real_ws = if let Some(tid) = suffix.strip_prefix("/devtools/page/") {
        if proxy.web.proxy_owner_of(tid).await.as_deref() != Some(owner_id.as_str()) {
            return;
        }
        format!("ws://127.0.0.1:{}{suffix}", info.port)
    } else {
        let Ok(ver) = proxy.web.browser_version_json(info.port).await else {
            return;
        };
        let Some(ws) = fstr(Some(&ver), "webSocketDebuggerUrl") else {
            return;
        };
        ws.to_owned()
    };
    if let Ok(Ok((up_ws, _))) = timeout(
        HTTP_READ_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(real_ws, Some(cfg), false),
    )
    .await
    {
        run_filtered_relay(proxy.web.clone(), owner_id, client_ws, up_ws).await;
    }
}

fn ws_err(status: StatusCode, body: &str) -> ErrorResponse {
    Response::builder()
        .status(status)
        .body(Some(body.to_owned()))
        .unwrap_or_else(|_| ErrorResponse::new(Some(body.to_owned())))
}

fn split_token_path(raw: &str) -> Option<(&str, &str)> {
    let (token, rest) = raw
        .split('?')
        .next()?
        .trim_start_matches('/')
        .split_once('/')?;
    (!token.is_empty()).then_some((token, rest))
}

fn extract_ws_path(ws_url: &str) -> Option<&str> {
    let rest = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))?;
    Some(&rest[rest.find('/')?..])
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = [(200, "OK"), (403, "Forbidden"), (404, "Not Found")]
        .into_iter()
        .find_map(|(s, r)| (s == status).then_some(r))
        .unwrap_or("Bad Gateway");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(test)]
use crate::workspace::web_stream::send_ws_timed as write;

#[cfg(test)]
#[path = "web_proxy_smoke.rs"]
mod smoke_tests;
