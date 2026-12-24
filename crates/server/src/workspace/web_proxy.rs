//! 极简回环 CDP 代理：复用常量时间令牌簿与并发连接上限，按需拉起 Hub 托管隔离 Chrome，
//! 支持按会话即时踢断吊销连接、严格人机控制权锁拦截、AI 光标精确归属与新建标签配额纳管。

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{Sink, StreamExt};
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};

use crate::fs_util::ensure_runtime_subdir;
use crate::workspace::browser_mcp::{BROWSER_TOKEN_FILE_ENV, sweep_orphan_configs};
use crate::workspace::loopback_mcp::{
    TokenBook, arm_shutdown, run_bounded_accept, sweep_orphan_tokens,
};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::extract_agent_pointer;
use crate::workspace::web_http::{read_http_head, validate_target_id};
use crate::workspace::web_stream::send_ws_timed;

#[path = "web_proxy_guard.rs"]
mod guard;
use guard::{
    ProxyGuardState, ResolvedTarget, UpstreamAction, cdp_proxy_error, filter_upstream_cdp_message,
    inspect_client_cdp_command, resolve_cdp_target_id,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;
const MAX_CONCURRENT_CONNS: usize = 64;
const BROWSER_TOKEN_PREFIX: &str = "browser-";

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
        if let Ok(token_dir) = ensure_runtime_subdir(web.data_dir(), Some("browser-tokens")) {
            sweep_orphan_tokens(&token_dir, BROWSER_TOKEN_PREFIX);
        }
        if let Ok(cfg_dir) = ensure_runtime_subdir(web.data_dir(), Some("browser-mcp")) {
            sweep_orphan_configs(&cfg_dir);
        }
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
            run_bounded_accept(
                stop,
                MAX_CONCURRENT_CONNS,
                "CDP 代理",
                || listener.accept(),
                |(stream, _), permit| {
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

    /// 吊销全部已签发令牌并即时断开所有活跃 CDP 代理连接（关闭 `browser_mcp_enabled` 或停机时调用）。
    pub fn revoke_all(&self) {
        for tx in crate::util::lock_unpoisoned(&self.tokens).revoke_all_returning_meta() {
            tx.send_replace(true);
        }
    }

    /// 停机时回收全部浏览器代理令牌文件并断开活跃连接。
    pub fn cleanup_all_tokens(&self) {
        self.revoke_all();
    }

    /// 为指定会话签发或复用回环 `--cdp-endpoint` 地址（供测试与直连调试使用）。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut book = crate::util::lock_unpoisoned(&self.tokens);
        let tok = book.ensure_in_memory_with(owner_id, || watch::channel(false).0);
        format!("http://127.0.0.1:{}/{tok}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（令牌通过 `0600` 文件经环境变量传入，绝不进入命令行 `argv`）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let data = data_dir.to_string_lossy();
        let token_dir = ensure_runtime_subdir(data_dir, Some("browser-tokens")).ok()?;
        let token_file = crate::util::lock_unpoisoned(&self.tokens).ensure_file_with(
            owner_id,
            &token_dir,
            BROWSER_TOKEN_PREFIX,
            || watch::channel(false).0,
        )?;
        let base_ep = format!("http://127.0.0.1:{}", self.addr.port());
        let args = [
            "browser-mcp",
            "--data-dir",
            &data,
            "--cdp-endpoint",
            &base_ep,
        ]
        .map(str::to_owned)
        .into();
        Some(ExternalMcpServer {
            name: "browser".into(),
            command,
            args,
            env: vec![(
                BROWSER_TOKEN_FILE_ENV.to_owned(),
                token_file.to_string_lossy().into_owned(),
            )],
        })
    }

    /// 归档根会话时吊销其 CDP 代理令牌并即时踢断该会话全部活跃 WebSocket 连接。
    pub fn revoke_owner(&self, owner_id: &str) {
        let cancel = crate::util::lock_unpoisoned(&self.tokens).revoke_returning_meta(owner_id);
        if let Some(tx) = cancel {
            tx.send_replace(true);
        }
    }

    fn resolve_token(&self, token: &str) -> Option<(String, watch::Receiver<bool>)> {
        let book = crate::util::lock_unpoisoned(&self.tokens);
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
            Some((owner_id, _)) => match proxy.web.ensure_browser().await {
                Err(e) => (502, json!({"error": e.to_string()})),
                Ok(info) if rest.trim_end_matches('/') == "json/version" => {
                    match crate::workspace::web_http::cdp_version_json(info.port).await {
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
                            .filter(|t| proxy.web.is_target_strictly_owned_by(&t.id, &owner_id))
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
            let Some((owner_id, revoked_rx)) = proxy.resolve_token(token) else {
                return Err(ws_err(StatusCode::FORBIDDEN, "forbidden"));
            };
            if let Some(page_id) = rest.strip_prefix("devtools/page/") {
                if validate_target_id(page_id).is_err() {
                    return Err(ws_err(StatusCode::BAD_REQUEST, "invalid target id"));
                }
                if !proxy.web.is_target_strictly_owned_by(page_id, &owner_id) {
                    return Err(ws_err(StatusCode::FORBIDDEN, "cross-session target denied"));
                }
            } else if let Some(browser_id) = rest.strip_prefix("devtools/browser/") {
                if validate_target_id(browser_id).is_err() {
                    return Err(ws_err(StatusCode::BAD_REQUEST, "invalid browser id"));
                }
                if let Some(cur) = proxy.web.current_browser_ws_path()
                    && cur != rest
                {
                    return Err(ws_err(StatusCode::NOT_FOUND, "browser endpoint mismatch"));
                }
            } else {
                return Err(ws_err(StatusCode::NOT_FOUND, "unsupported cdp path"));
            }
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
    if page_target_id.is_empty()
        && proxy.web.current_browser_ws_path().as_deref() != Some(rest.as_str())
    {
        return;
    }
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
    let mut guard = ProxyGuardState::new();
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
                    match prepare_client_ws_msg(
                        &proxy.web,
                        &owner_id,
                        &page_target_id,
                        &mut guard,
                        &mut last_pointer_at,
                        m,
                    )
                    .await
                    {
                        Ok(outbound) => {
                            if !send_ws_timed(&mut u_sink, outbound).await || closing {
                                break;
                            }
                        }
                        Err(err) => {
                            if !send_ws_timed(&mut c_sink, Message::Text(err.to_string().into())).await {
                                break;
                            }
                        }
                    }
                }
                _ => break,
            },
            msg = u_rx.next() => match msg {
                Some(Ok(m)) => {
                    let out = if let Message::Text(ref txt) = m
                        && let Ok(val) = serde_json::from_str::<Value>(txt)
                    {
                        match filter_upstream_cdp_message(
                            &proxy.web,
                            &owner_id,
                            val,
                            &mut guard,
                        ) {
                            UpstreamAction::Forward => Some(m),
                            UpstreamAction::Rewrite(rewritten) => {
                                Some(Message::Text(rewritten.to_string().into()))
                            }
                            UpstreamAction::ForwardMany {
                                to_client,
                                to_upstream,
                            } => {
                                if !send_all_json(&mut u_sink, to_upstream).await
                                    || !send_all_json(&mut c_sink, to_client).await
                                {
                                    break;
                                }
                                None
                            }
                            UpstreamAction::Drop => None,
                            UpstreamAction::DropAndSendUpstream(cmds) => {
                                if !send_all_json(&mut u_sink, cmds).await {
                                    break;
                                }
                                None
                            }
                        }
                    } else {
                        Some(m)
                    };
                    if let Some(out) = out {
                        let closing = matches!(out, Message::Close(_));
                        if !send_ws_timed(&mut c_sink, out).await || closing {
                            break;
                        }
                    }
                }
                _ => break,
            },
        }
    }
}

async fn prepare_client_ws_msg(
    web: &WebPreviewManager,
    owner_id: &str,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
    last_pointer_at: &mut Option<tokio::time::Instant>,
    msg: Message,
) -> Result<Message, Value> {
    match msg {
        Message::Text(ref txt) => {
            let mut val = match serde_json::from_str::<Value>(txt) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return Err(cdp_proxy_error(
                        None,
                        None,
                        "安全限制：仅允许合法的 CDP JSON 对象指令帧",
                        "invalid_cdp_message",
                    ));
                }
            };
            let Some(method) = val.get("method").and_then(Value::as_str).map(str::to_owned) else {
                return Err(cdp_proxy_error(
                    val.get("id"),
                    val.get("sessionId"),
                    "安全限制：CDP 请求帧缺少合法 method 字段",
                    "invalid_cdp_message",
                ));
            };
            if let Some(err) =
                inspect_client_cdp_command(web, owner_id, &method, &mut val, page_target_id, guard)
                    .await
            {
                return Err(err);
            }
            if let Some(params) = val.get("params")
                && let Some((x, y, action)) = extract_agent_pointer(&method, params)
            {
                let tid = match resolve_cdp_target_id(
                    &method,
                    &val,
                    &guard.session_targets,
                    page_target_id,
                ) {
                    ResolvedTarget::Target(t) => t,
                    _ => "",
                };
                let now = tokio::time::Instant::now();
                let throttle = matches!(action, mesh_protocol::WebPointerAction::Move)
                    && last_pointer_at.is_some_and(|t| {
                        now.saturating_duration_since(t) < Duration::from_millis(80)
                    });
                if !throttle {
                    *last_pointer_at = Some(now);
                    web.notify_agent_pointer(owner_id, tid, x, y, action);
                }
            }
            // 一律重序列化校验/改写后的 JSON 对象，杜绝原始文本解析器差异绕过。
            Ok(Message::Text(val.to_string().into()))
        }
        Message::Binary(_) => Err(cdp_proxy_error(
            None,
            None,
            "安全限制：禁止向 CDP 代理发送二进制帧",
            "invalid_cdp_message",
        )),
        other => Ok(other),
    }
}

async fn handle_conn(proxy: Arc<WebCdpProxy>, mut stream: TcpStream) {
    let Ok((raw, end)) = read_http_head(&mut stream, MAX_HTTP_REQ_BYTES, HTTP_READ_TIMEOUT).await
    else {
        return;
    };
    let head = String::from_utf8_lossy(&raw[..end]);
    if is_upgrade(&head) {
        handle_ws(proxy, PrefixedStream::new(raw, stream)).await;
    } else {
        handle_http(proxy, stream, &head).await;
    }
}

fn is_upgrade(head: &str) -> bool {
    head.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("upgrade")
                && value
                    .split(',')
                    .any(|v| v.trim().eq_ignore_ascii_case("websocket"))
        })
    })
}

struct PrefixedStream {
    prefix: io::Cursor<Vec<u8>>,
    stream: TcpStream,
}

impl PrefixedStream {
    fn new(raw: Vec<u8>, stream: TcpStream) -> Self {
        Self {
            prefix: io::Cursor::new(raw),
            stream,
        }
    }
}

impl AsyncRead for PrefixedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prefix.position() < self.prefix.get_ref().len() as u64 {
            Pin::new(&mut self.prefix).poll_read(cx, buf)
        } else {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }
}

impl AsyncWrite for PrefixedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

async fn send_all_json(sink: &mut (impl Sink<Message> + Unpin), frames: Vec<Value>) -> bool {
    for frame in frames {
        if !send_ws_timed(sink, Message::Text(frame.to_string().into())).await {
            return false;
        }
    }
    true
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

#[cfg(test)]
#[path = "web_proxy_isolation_tests.rs"]
mod proxy_isolation_tests;

#[cfg(test)]
#[path = "web_proxy_smoke.rs"]
mod proxy_smoke_tests;
