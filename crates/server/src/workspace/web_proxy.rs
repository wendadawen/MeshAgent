//! 极简回环 CDP 代理：复用常量时间令牌簿与并发连接上限，按需拉起 Hub 托管隔离 Chrome，
//! 支持按会话即时踢断吊销连接、受控白名单与路径策略鉴权、AI 光标精确归属与新建标签配额纳管。

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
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
use crate::workspace::browser_mcp::{
    BROWSER_OWNER_ID_ENV, BROWSER_TOKEN_FILE_ENV, sweep_orphan_configs,
};
use crate::workspace::loopback_mcp::{
    TokenBook, arm_shutdown, run_bounded_accept, sweep_orphan_tokens,
};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_control::{cdp_error_response, extract_agent_pointer};
use crate::workspace::web_http::{read_http_head, validate_target_id};
use crate::workspace::web_stream::send_ws_timed;

#[path = "web_proxy_guard.rs"]
mod guard;
#[path = "web_proxy_io.rs"]
mod io_util;
pub use guard::UpstreamAction;
use guard::{
    ProxyGuardState, ResolvedTarget, filter_upstream_cdp_message, inspect_client_cdp_command,
    resolve_cdp_target_id,
};

/// 单条 CDP 连接的指令鉴权与上游事件过滤状态句柄。
pub struct CdpGuardSession {
    page_target_id: String,
    state: ProxyGuardState,
}

impl CdpGuardSession {
    pub fn new(page_target_id: &str, blocked_ports: &[u16]) -> Self {
        Self {
            page_target_id: page_target_id.to_owned(),
            state: ProxyGuardState::for_connection(page_target_id, blocked_ports),
        }
    }

    pub async fn inspect_client_command(
        &mut self,
        web: &WebPreviewManager,
        owner_id: &str,
        val: &mut Value,
    ) -> Option<Value> {
        let method = val.get("method").and_then(Value::as_str)?.to_owned();
        let state = &mut self.state;
        inspect_client_cdp_command(web, owner_id, &method, val, &self.page_target_id, state).await
    }

    pub fn filter_upstream(
        &mut self,
        web: &WebPreviewManager,
        owner_id: &str,
        val: Value,
    ) -> UpstreamAction {
        filter_upstream_cdp_message(web, owner_id, val, &mut self.state)
    }

    pub fn has_session(&self, sid: &str) -> bool {
        self.state.session_targets.contains_key(sid)
    }
}
use io_util::{
    PrefixedStream, extract_ws_path, is_upgrade, send_all_json, split_token_path, wait_revoked,
    write_http_json, ws_err,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQ_BYTES: usize = 8192;
const MAX_CONCURRENT_CONNS: usize = 64;
const BROWSER_TOKEN_PREFIX: &str = "browser-";

/// 令牌簿与启用开关共用同一把锁，彻底消除关闭 `browser_mcp_enabled` 时的 TOCTOU 签发窗口。
struct ProxyTokens {
    enabled: bool,
    book: TokenBook<watch::Sender<bool>>,
}

/// 后台 accept 与连接协程共享的内部状态（不反向持有 `WebCdpProxy`，避免强 `Arc` 环泄漏端口与令牌文件）。
struct ProxyInner {
    addr: SocketAddr,
    web: WebPreviewManager,
    tokens: StdMutex<ProxyTokens>,
}

impl ProxyInner {
    fn resolve_token(&self, token: &str) -> Option<(String, watch::Receiver<bool>)> {
        let state = crate::util::lock_unpoisoned(&self.tokens);
        state
            .enabled
            .then(|| state.book.resolve(token))
            .flatten()
            .map(|(o, tx)| (o.to_owned(), tx.subscribe()))
    }
}

/// Hub 托管的回环 CDP 代理（仅监听本机回环、按需唤醒浏览器、透明双向转发）。
pub struct WebCdpProxy {
    addr: SocketAddr,
    inner: Arc<ProxyInner>,
    shutdown: Arc<Notify>,
}

impl Drop for WebCdpProxy {
    fn drop(&mut self) {
        self.set_enabled(false);
        self.shutdown.notify_waiters();
    }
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
        web.set_proxy_port(addr.port());
        let shutdown = Arc::new(Notify::new());
        let inner = Arc::new(ProxyInner {
            addr,
            web,
            tokens: StdMutex::new(ProxyTokens {
                enabled: true,
                book: TokenBook::default(),
            }),
        });
        let bg = Arc::clone(&inner);
        let stop = arm_shutdown(&shutdown);
        tokio::spawn(async move {
            let (running, _) = watch::channel(());
            run_bounded_accept(
                stop,
                MAX_CONCURRENT_CONNS,
                "CDP 代理",
                || listener.accept(),
                |(stream, _), permit| {
                    let conn = handle_conn(Arc::clone(&bg), stream);
                    let mut stop = running.subscribe();
                    tokio::spawn(async move {
                        let _permit = permit;
                        tokio::select! { _ = stop.changed() => {}, _ = conn => {} }
                    });
                },
            )
            .await;
        });
        Ok(Arc::new(Self {
            addr,
            inner,
            shutdown,
        }))
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 切换代理启用闩锁：禁用时在同一把锁内关闭签发、吊销全部令牌并断开活跃连接；重新开启后恢复签发。
    pub fn set_enabled(&self, enabled: bool) {
        let revoked = {
            let mut state = crate::util::lock_unpoisoned(&self.inner.tokens);
            state.enabled = enabled;
            if enabled {
                Vec::new()
            } else {
                state.book.revoke_all_returning_meta()
            }
        };
        for tx in revoked {
            tx.send_replace(true);
        }
    }

    /// 返回当前代理是否处于允许签发与鉴权的启用状态。
    pub fn is_enabled(&self) -> bool {
        crate::util::lock_unpoisoned(&self.inner.tokens).enabled
    }

    /// 吊销全部已签发令牌并即时断开所有活跃 CDP 代理连接。
    pub fn revoke_all(&self) {
        let revoked = crate::util::lock_unpoisoned(&self.inner.tokens)
            .book
            .revoke_all_returning_meta();
        for tx in revoked {
            tx.send_replace(true);
        }
    }

    /// 停机时关闭代理闩锁、回收全部浏览器代理令牌文件并断开活跃连接。
    pub fn cleanup_all_tokens(&self) {
        self.set_enabled(false);
    }

    /// 为指定会话签发或复用回环 `--cdp-endpoint` 地址（禁用态返回空串且不写入令牌簿）。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut state = crate::util::lock_unpoisoned(&self.inner.tokens);
        if !state.enabled {
            return String::new();
        }
        let tok = state
            .book
            .ensure_in_memory_with(owner_id, || watch::channel(false).0);
        format!("http://127.0.0.1:{}/{tok}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（禁用态直接返回 `None`，不落盘任何令牌文件）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        if !self.is_enabled() {
            return None;
        }
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let data = data_dir.to_string_lossy();
        let token_dir = ensure_runtime_subdir(data_dir, Some("browser-tokens")).ok()?;
        let token_file = {
            let mut state = crate::util::lock_unpoisoned(&self.inner.tokens);
            if !state.enabled {
                return None;
            }
            state
                .book
                .ensure_file_with(owner_id, &token_dir, BROWSER_TOKEN_PREFIX, || {
                    watch::channel(false).0
                })?
        };
        let base_ep = format!("http://127.0.0.1:{}", self.inner.addr.port());
        let args = [
            "browser-mcp",
            "--data-dir",
            &data,
            "--cdp-endpoint",
            &base_ep,
        ]
        .map(str::to_owned)
        .into();
        let tok_env = (
            BROWSER_TOKEN_FILE_ENV.to_owned(),
            token_file.to_string_lossy().into_owned(),
        );
        Some(ExternalMcpServer {
            name: "browser".into(),
            command,
            args,
            env: vec![
                tok_env,
                (BROWSER_OWNER_ID_ENV.to_owned(), owner_id.to_owned()),
            ],
        })
    }

    /// 归档根会话时吊销其 CDP 代理令牌并即时踢断该会话全部活跃 WebSocket 连接。
    pub fn revoke_owner(&self, owner_id: &str) {
        let cancel = crate::util::lock_unpoisoned(&self.inner.tokens)
            .book
            .revoke_returning_meta(owner_id);
        if let Some(tx) = cancel {
            tx.send_replace(true);
        }
    }
}

async fn handle_http(proxy: Arc<ProxyInner>, mut stream: TcpStream, req: &str) {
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

async fn handle_ws(proxy: Arc<ProxyInner>, stream: PrefixedStream) {
    let mut target_info: Option<(String, watch::Receiver<bool>, String)> = None;
    let mut cfg = WebSocketConfig::default();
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
    let mut guard =
        ProxyGuardState::for_connection(&page_target_id, &[info.port, proxy.addr.port()]);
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
                    return Err(cdp_error_response(
                        None,
                        None,
                        "安全限制：仅允许合法的 CDP JSON 对象指令帧",
                        "invalid_cdp_message",
                    ));
                }
            };
            let Some(method) = val.get("method").and_then(Value::as_str).map(str::to_owned) else {
                return Err(cdp_error_response(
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
            Ok(Message::Text(val.to_string().into()))
        }
        Message::Binary(_) => Err(cdp_error_response(
            None,
            None,
            "安全限制：禁止向 CDP 代理发送二进制帧",
            "invalid_cdp_message",
        )),
        other => Ok(other),
    }
}

async fn handle_conn(proxy: Arc<ProxyInner>, mut stream: TcpStream) {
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

#[cfg(test)]
#[path = "web_proxy_isolation_tests.rs"]
mod proxy_isolation_tests;

#[cfg(test)]
#[path = "web_proxy_smoke.rs"]
mod proxy_smoke_tests;
