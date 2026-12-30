//! 极简回环 CDP 代理：复用常量时间令牌簿与并发连接上限，经 `WebPreviewManager` 代理桌面端内置 Chromium，
//! 支持按会话即时踢断吊销连接、受控白名单与路径策略鉴权、上游 Bearer 令牌透传与新建标签配额纳管。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use mesh_protocol::ExternalMcpServer;
use serde_json::Value;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    Message,
    client::IntoClientRequest,
    handshake::server::{ErrorResponse, Request, Response},
    http::{HeaderValue, StatusCode},
    protocol::WebSocketConfig,
};

use crate::fs_util::ensure_runtime_subdir;
use crate::workspace::browser_mcp::{
    BROWSER_OWNER_ID_ENV, BROWSER_TOKEN_FILE_ENV, sweep_orphan_configs,
};
use crate::workspace::loopback_mcp::{arm_shutdown, run_bounded_accept, sweep_orphan_tokens};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_http::{read_http_head, validate_target_id};

#[path = "web_proxy_guard.rs"]
mod guard;
#[path = "web_proxy_http.rs"]
mod http_route;
#[path = "web_proxy_io.rs"]
mod io_util;
pub use guard::{CdpGuardSession, UpstreamAction};
use guard::{
    PendingReservations, ProxyGuardState, filter_upstream_cdp_message_with_res,
    inspect_client_cdp_command_with_res,
};
use http_route::handle_http;
use io_util::{
    PrefixedStream, ProxyTokens, cdp_error_response, send_all_json, send_ws_timed,
    split_token_path, wait_revoked, ws_err,
};

struct WsReservationDrop<'a> {
    web: &'a WebPreviewManager,
    owner_id: &'a str,
    reservations: PendingReservations,
}

impl Drop for WsReservationDrop<'_> {
    fn drop(&mut self) {
        self.reservations.release_all(self.web, self.owner_id);
    }
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_WS_PAYLOAD_BYTES: usize = 64 << 20;
const MAX_HTTP_REQ_BYTES: usize = 8192;
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_CONNS_PER_OWNER: usize = 8;
const BROWSER_TOKEN_PREFIX: &str = "browser-";

struct OwnerConnGuard {
    inner: Arc<ProxyInner>,
    owner_id: String,
}

impl Drop for OwnerConnGuard {
    fn drop(&mut self) {
        let mut counts = crate::util::lock_unpoisoned(&self.inner.owner_conns);
        if let Some(count) = counts.get_mut(&self.owner_id) {
            if *count <= 1 {
                counts.remove(&self.owner_id);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 后台 accept 与连接协程共享的内部状态（不反向持有 `WebCdpProxy`，避免强 `Arc` 环泄漏端口与令牌文件）。
struct ProxyInner {
    addr: SocketAddr,
    web: WebPreviewManager,
    tokens: StdMutex<ProxyTokens>,
    owner_conns: StdMutex<HashMap<String, usize>>,
}

impl ProxyInner {
    fn try_acquire_owner_conn(self: &Arc<Self>, owner_id: &str) -> Option<OwnerConnGuard> {
        let mut counts = crate::util::lock_unpoisoned(&self.owner_conns);
        let cur = counts.get(owner_id).copied().unwrap_or(0);
        if cur >= MAX_CONNS_PER_OWNER {
            return None;
        }
        counts.insert(owner_id.to_owned(), cur + 1);
        Some(OwnerConnGuard {
            inner: Arc::clone(self),
            owner_id: owner_id.to_owned(),
        })
    }

    fn resolve_token(&self, token: &str) -> Option<(String, watch::Receiver<bool>)> {
        crate::util::lock_unpoisoned(&self.tokens).resolve(token)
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
            tokens: StdMutex::new(ProxyTokens::new()),
            owner_conns: StdMutex::new(HashMap::new()),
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

    /// 为指定会话签发或复用回环 `--cdp-endpoint` 地址（禁用或已吊销态返回空串且不写入令牌簿）。
    pub fn endpoint_for_owner(&self, owner_id: &str) -> String {
        let mut state = crate::util::lock_unpoisoned(&self.inner.tokens);
        if !state.is_owner_allowed(owner_id) {
            return String::new();
        }
        let tok = state
            .book
            .ensure_in_memory_with(owner_id, || watch::channel(false).0);
        format!("http://127.0.0.1:{}/{tok}", self.addr.port())
    }

    /// 生成挂载给当前会话的专属 `browser` MCP 配置（禁用或已吊销态直接返回 `None`，不落盘任何令牌文件）。
    pub fn mcp_for_owner(&self, owner_id: &str, data_dir: &Path) -> Option<ExternalMcpServer> {
        if !crate::util::lock_unpoisoned(&self.inner.tokens).is_owner_allowed(owner_id) {
            return None;
        }
        let command = std::env::current_exe().ok()?.to_string_lossy().into_owned();
        let data = data_dir.to_string_lossy();
        let token_dir = ensure_runtime_subdir(data_dir, Some("browser-tokens")).ok()?;
        let token_file = {
            let mut state = crate::util::lock_unpoisoned(&self.inner.tokens);
            if !state.is_owner_allowed(owner_id) {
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

    /// 归档根会话时置位吊销封禁、回收其 CDP 代理令牌并即时踢断该会话全部活跃 WebSocket 连接。
    pub fn revoke_owner(&self, owner_id: &str) {
        let cancel = crate::util::lock_unpoisoned(&self.inner.tokens).revoke_owner(owner_id);
        if let Some(tx) = cancel {
            tx.send_replace(true);
        }
    }

    /// 取消归档根会话时显式解除 CDP 代理令牌签发封禁。
    pub fn reopen_owner(&self, owner_id: &str) {
        crate::util::lock_unpoisoned(&self.inner.tokens).reopen_owner(owner_id);
    }
}

async fn handle_ws(proxy: Arc<ProxyInner>, stream: PrefixedStream) {
    let mut target_info: Option<(String, watch::Receiver<bool>, String, OwnerConnGuard)> = None;
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_PAYLOAD_BYTES);
    cfg.max_frame_size = Some(MAX_WS_PAYLOAD_BYTES);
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
            let Some(conn_guard) = proxy.try_acquire_owner_conn(&owner_id) else {
                return Err(ws_err(
                    StatusCode::TOO_MANY_REQUESTS,
                    "session cdp connection limit reached",
                ));
            };
            if let Some(page_id) = rest.strip_prefix("devtools/page/") {
                if validate_target_id(page_id).is_err() {
                    return Err(ws_err(StatusCode::BAD_REQUEST, "invalid target id"));
                }
                if !proxy.web.is_target_owned(page_id, &owner_id) {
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
            target_info = Some((owner_id, revoked_rx, rest.to_owned(), conn_guard));
            Ok(resp)
        },
        Some(cfg),
    )
    .await;
    let (Ok(client_ws), Some((owner_id, mut revoked_rx, rest, _conn_guard))) =
        (accept, target_info)
    else {
        return;
    };
    if *revoked_rx.borrow() {
        return;
    }
    let Ok((up_port, up_token)) = proxy.web.desktop_browser_upstream() else {
        return;
    };
    let page_target_id = rest.strip_prefix("devtools/page/").unwrap_or("").to_owned();
    if page_target_id.is_empty() {
        let Ok(expected_path) = proxy.web.resolve_browser_ws_path().await else {
            return;
        };
        if expected_path != rest {
            return;
        }
    }
    let up_url = format!("ws://127.0.0.1:{up_port}/{rest}");
    let Ok(mut req) = up_url.into_client_request() else {
        return;
    };
    if let Some(tok) = up_token.as_deref() {
        let Ok(val) = HeaderValue::from_str(&format!("Bearer {tok}")) else {
            return;
        };
        req.headers_mut().insert("Authorization", val);
    }
    // 透传归属根会话 ID 给桌面端 CDP 代理，使 AI 新建的网页标签精准归属到对应会话而不跨会话串台。
    if !owner_id.is_empty()
        && owner_id.len() <= 128
        && owner_id.bytes().all(|b| b > 0x20 && b < 0x7f)
        && let Ok(val) = HeaderValue::from_str(&owner_id)
    {
        req.headers_mut().insert("X-Mesh-Owner", val);
    }
    let Ok(Ok((up_ws, _))) = timeout(
        WRITE_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(req, Some(cfg), false),
    )
    .await
    else {
        return;
    };

    let (mut c_sink, mut c_rx) = client_ws.split();
    let (mut u_sink, mut u_rx) = up_ws.split();
    let mut guard = ProxyGuardState::for_connection(&page_target_id, &[up_port, proxy.addr.port()]);
    // RAII 守卫确保连接正常退出、报错或被 tokio::select! 取消时均同步按代际释放预占。
    let mut res_guard = WsReservationDrop {
        web: &proxy.web,
        owner_id: &owner_id,
        reservations: PendingReservations::default(),
    };
    let mut idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
    loop {
        tokio::select! {
            biased;
            _ = wait_revoked(&mut revoked_rx) => {
                let _ = send_ws_timed(&mut c_sink, Message::Close(None)).await;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                let _ = send_ws_timed(&mut c_sink, Message::Close(None)).await;
                break;
            }
            msg = c_rx.next() => match msg {
                Some(Ok(m)) => {
                    idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
                    let closing = matches!(m, Message::Close(_));
                    let prep = tokio::select! {
                        biased;
                        _ = wait_revoked(&mut revoked_rx) => {
                            let _ = send_ws_timed(&mut c_sink, Message::Close(None)).await;
                            break;
                        }
                        res = prepare_client_ws_msg(
                            &proxy.web,
                            &owner_id,
                            &page_target_id,
                            &mut guard,
                            &mut res_guard.reservations,
                            m,
                        ) => res,
                    };
                    match prep {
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
                Some(Err(err)) => {
                    tracing::warn!(owner_id, error = %err, "CDP 客户端连接读异常，断开转发");
                    break;
                }
                None => break,
            },
            msg = u_rx.next() => match msg {
                Some(Ok(m)) => {
                    idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
                    let out = match m {
                        Message::Text(ref txt) => {
                            let Ok(val) = serde_json::from_str::<Value>(txt) else {
                                continue;
                            };
                            if !val.is_object() {
                                continue;
                            }
                            match filter_upstream_cdp_message_with_res(
                                &proxy.web,
                                &owner_id,
                                val,
                                &mut guard,
                                &mut res_guard.reservations,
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
                        }
                        Message::Binary(_) => continue,
                        other => Some(other),
                    };
                    if let Some(out) = out {
                        let closing = matches!(out, Message::Close(_));
                        if !send_ws_timed(&mut c_sink, out).await || closing {
                            break;
                        }
                    }
                }
                Some(Err(err)) => {
                    tracing::warn!(owner_id, error = %err, "CDP 上游连接读异常，断开转发");
                    break;
                }
                None => break,
            },
        }
    }
}

async fn prepare_client_ws_msg(
    web: &WebPreviewManager,
    owner_id: &str,
    page_target_id: &str,
    guard: &mut ProxyGuardState,
    reservations: &mut PendingReservations,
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
            if let Some(err) = inspect_client_cdp_command_with_res(
                web,
                owner_id,
                &method,
                &mut val,
                page_target_id,
                guard,
                reservations,
            )
            .await
            {
                return Err(err);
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
    if io_util::is_upgrade(&head) {
        // 升级握手前若为已鉴权的浏览器级 WS 且尚未缓存调试路径，先拉取一次以在 HTTP 阶段拒绝错误实例 ID。
        let should_resolve = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(split_token_path)
            .is_some_and(|(token, rest)| {
                proxy.resolve_token(token).is_some()
                    && rest.trim_end_matches('/').starts_with("devtools/browser/")
                    && proxy.web.current_browser_ws_path().is_none()
            });
        if should_resolve {
            let _ = proxy.web.resolve_browser_ws_path().await;
        }
        handle_ws(proxy, PrefixedStream::new(raw, stream)).await;
    } else {
        handle_http(proxy, stream, &head).await;
    }
}

#[cfg(test)]
#[path = "web_proxy_isolation_tests.rs"]
mod proxy_isolation_tests;
