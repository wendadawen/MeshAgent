//! 极简 WSS 盲转中继核心实现。
//!
//! 路径约定：
//! - `GET`/`HEAD /health`：健康检查（返回 HTTP 200，独立于 `/link` 预握手配额池）。
//! - `WS  /hub?node_id=<id>`（`Authorization: Bearer <secret>`）：Hub 控制通道（16 KiB 单帧上限），
//!   下行推送 `accept` 建桥通知，收到 Hub 的 `unlock` 后返回 `unlock_ack` 大帧放行回执。
//! - `WS  /link?node_id=<id>`：Link 发起远端接入（拒绝浏览器 Origin，读限额 48 KiB 直到目标 Hub 鉴权后显式 `unlock`）。
//! - `WS  /bridge?conn_id=<id>`（`Authorization: Bearer <secret>`）：Hub 按通知建立单次桥接通道。

#[path = "relay_handlers.rs"]
mod handlers;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use mesh_transport::shared::{
    CONTROL_WS_MESSAGE_BYTES, LimitedStream, MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, accept_tcp,
    configure_tcp_keepalive, control_ws_config, unmap_ipv4, ws_config as relay_ws_config,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::ORIGIN;
use tracing::{debug, warn};

use crate::frame_gate::{FrameGate, MAX_CONTROL_MESSAGE_FRAGMENTS};
use crate::guard::{
    ClientIpHeader, IpConnPermit, IpGuard, PRE_BRIDGE_READ_LIMIT, PrefixedStream,
    RawHandshakePermit, UnauthLease, bearer_token, check_token, drain_request_headers, http_reply,
    parse_query, read_request_line, require_param, resolve_client_ip,
};
use crate::pipe::InflightQuota;
use handlers::{BridgeWaiterPayload, handle_bridge, handle_hub, handle_link, pre_auth_hub_family};

const REQUEST_LINE_TIMEOUT: Duration = Duration::from_secs(2);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// 非 WebSocket 短响应（`/health`、`400`）排空请求头并回写关闭的紧凑预算。
const HTTP_SHORT_REPLY_TIMEOUT: Duration = Duration::from_millis(200);
/// 预握手池过载 `503` 快速拒接的极短排空与回写预算。
const OVERLOAD_REPLY_TIMEOUT: Duration = Duration::from_millis(50);
/// 优雅退出时等待活跃连接发送 WS Close 并收尾的硬超时（略高于单连接 2s 关闭预算）。
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(2500);
/// 预握手配额分层隔离：首行快读（256）、`/hub`+`/bridge` 预握手（128）、`/link` 预握手（128）。
const MAX_REQUEST_LINE_CONNS: usize = 256;
const MAX_HUB_PRE_HANDSHAKE_CONNS: usize = 128;
const MAX_LINK_PRE_HANDSHAKE_CONNS: usize = 128;
const MAX_LINK_CONNS: usize = 640;
/// `/hub` 控制通道与 `/bridge` 数据连接独立限额，避免桥接打满时同 `node_id` Hub 重连自锁 503。
const MAX_HUB_CONTROL_CONNS: usize = 128;
const MAX_HUB_BRIDGE_CONNS: usize = 384;
/// 首行预读池饱和时并发回写 `503` 的有界配额，避免零响应静默断连且不放大并发内存。
const MAX_OVERLOAD_REPLY_CONNS: usize = 64;

/// 中继运行配置。
#[derive(Debug, Clone, Default)]
pub struct RelayConfig {
    /// 可选 Hub 注册口令；设置后 `/hub` 与 `/bridge` 必须经 `Authorization: Bearer` 校验。
    pub token: Option<String>,
    /// 除本机回环外可信反向代理 IP 列表（配合 `ClientIpHeader` 决定是否读取转发头）。
    pub trusted_proxies: Vec<IpAddr>,
}

#[derive(Clone, Copy)]
struct PreHandshakeLimits {
    request_line: usize,
    hub: usize,
    link: usize,
}

impl Default for PreHandshakeLimits {
    fn default() -> Self {
        Self {
            request_line: MAX_REQUEST_LINE_CONNS,
            hub: MAX_HUB_PRE_HANDSHAKE_CONNS,
            link: MAX_LINK_PRE_HANDSHAKE_CONNS,
        }
    }
}

struct HubEntry {
    generation: u64,
    slot: OwnedSemaphorePermit,
    stop: oneshot::Sender<()>,
    tx: mpsc::Sender<String>,
}

struct ActiveLink {
    node_id: String,
    /// 登记该 Link 时所属的 Hub 代际，防止旧 Hub 凭接管前收到的 `conn_id` 劫持流量。
    hub_gen: u64,
    // 仅待建桥阶段持有发送端；/bridge 只可领取一次。
    waiter: Option<oneshot::Sender<BridgeWaiterPayload>>,
    budget: Arc<AtomicUsize>,
    unauth: UnauthLease,
}

struct RelayState {
    token: Option<String>,
    trusted_proxies: Vec<IpAddr>,
    client_ip_header: ClientIpHeader,
    next_hub_gen: AtomicU64,
    /// 锁顺序铁律：同时需要两把锁时必须先锁 `hubs` 再锁 `active_links`，且严禁跨 `.await` 持锁。
    hubs: StdMutex<HashMap<String, HubEntry>>,
    active_links: StdMutex<HashMap<String, ActiveLink>>,
    hub_pre_handshake_slots: Arc<Semaphore>,
    link_pre_handshake_slots: Arc<Semaphore>,
    link_slots: Arc<Semaphore>,
    hub_control_slots: Arc<Semaphore>,
    bridge_slots: Arc<Semaphore>,
    ip_guard: Arc<IpGuard>,
    inflight_quota: InflightQuota,
    shutdown: watch::Sender<bool>,
}

enum Route {
    Hub {
        node_id: String,
        slot: Option<OwnedSemaphorePermit>,
    },
    Link {
        node_id: String,
        ip_permit: IpConnPermit,
        slot: OwnedSemaphorePermit,
    },
    Bridge {
        conn_id: String,
        slot: OwnedSemaphorePermit,
    },
}

impl RelayState {
    fn new_with_limits(
        config: RelayConfig,
        client_ip_header: ClientIpHeader,
        limits: PreHandshakeLimits,
    ) -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            token: config.token.filter(|t| !t.trim().is_empty()),
            trusted_proxies: config.trusted_proxies.into_iter().map(unmap_ipv4).collect(),
            client_ip_header,
            next_hub_gen: AtomicU64::new(1),
            hubs: StdMutex::new(HashMap::new()),
            active_links: StdMutex::new(HashMap::new()),
            hub_pre_handshake_slots: Arc::new(Semaphore::new(limits.hub)),
            link_pre_handshake_slots: Arc::new(Semaphore::new(limits.link)),
            link_slots: Arc::new(Semaphore::new(MAX_LINK_CONNS)),
            hub_control_slots: Arc::new(Semaphore::new(MAX_HUB_CONTROL_CONNS)),
            bridge_slots: Arc::new(Semaphore::new(MAX_HUB_BRIDGE_CONNS)),
            ip_guard: Arc::new(IpGuard::default()),
            inflight_quota: InflightQuota::default(),
            shutdown,
        }
    }

    fn lock_hubs(&self) -> MutexGuard<'_, HashMap<String, HubEntry>> {
        self.hubs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_links(&self) -> MutexGuard<'_, HashMap<String, ActiveLink>> {
        self.active_links.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn new(config: RelayConfig) -> Self {
        Self::new_with_limits(
            config,
            ClientIpHeader::default(),
            PreHandshakeLimits::default(),
        )
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// 在已绑定的 TCP 监听器上运行中继服务，直到任务被取消。
pub async fn serve(listener: TcpListener, config: RelayConfig) -> std::io::Result<()> {
    serve_with_shutdown(
        listener,
        config,
        ClientIpHeader::default(),
        std::future::pending(),
    )
    .await
}

/// 在已绑定的 TCP 监听器上运行中继服务；收到 `shutdown` 信号后停止 `accept`，通知活跃连接限时发 WS Close 后再退出。
pub async fn serve_with_shutdown(
    listener: TcpListener,
    config: RelayConfig,
    client_ip_header: ClientIpHeader,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    serve_inner(
        listener,
        config,
        client_ip_header,
        PreHandshakeLimits::default(),
        shutdown,
    )
    .await
}

async fn serve_inner(
    listener: TcpListener,
    config: RelayConfig,
    client_ip_header: ClientIpHeader,
    limits: PreHandshakeLimits,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    let state = Arc::new(RelayState::new_with_limits(
        config,
        client_ip_header,
        limits,
    ));
    let request_line_slots = Arc::new(Semaphore::new(limits.request_line));
    let overload_reply_slots = Arc::new(Semaphore::new(MAX_OVERLOAD_REPLY_CONNS));
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);

    'accept: loop {
        let accept = accept_tcp(&listener);
        tokio::pin!(accept);
        let (mut stream, peer) = loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break 'accept,
                Some(done) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(err) = done {
                        warn!(error = %err, "中继连接任务异常退出");
                    }
                }
                pair = &mut accept => break pair,
            }
        };
        let raw_ip_permit = match state
            .ip_guard
            .try_enter_raw_handshake(peer.ip(), &state.trusted_proxies)
        {
            Ok(p) => p,
            Err(_) => {
                debug!(peer = %peer, "单 IP 预握手并发超限，拒绝新连接");
                continue;
            }
        };
        let Ok(req_line_permit) = Arc::clone(&request_line_slots).try_acquire_owned() else {
            warn!(peer = %peer, "中继首行预读队列已满，返回 503 拒接");
            if let Ok(reply_permit) = Arc::clone(&overload_reply_slots).try_acquire_owned() {
                let mut shutdown_rx = state.shutdown.subscribe();
                connections.spawn(async move {
                    let _permit = reply_permit;
                    let deadline = Instant::now() + OVERLOAD_REPLY_TIMEOUT;
                    reply_http_non_ws(
                        &mut stream,
                        &[],
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        OVERLOAD_REPLY_TIMEOUT,
                        deadline,
                        &mut shutdown_rx,
                    )
                    .await;
                });
            }
            continue;
        };
        let state = Arc::clone(&state);
        connections.spawn(async move {
            if let Err(err) = handle_tcp(stream, peer, state, req_line_permit, raw_ip_permit).await
            {
                debug!(peer = %peer, error = %err, "中继连接结束");
            }
        });
    }

    // 停止监听并通知全部活跃连接发送 WS Close，超时后强制收尾避免进程挂死。
    drop(listener);
    let _ = state.shutdown.send(true);
    let drain = async {
        while let Some(done) = connections.join_next().await {
            if let Err(err) = done {
                warn!(error = %err, "中继连接优雅收尾异常");
            }
        }
    };
    if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        warn!(
            remaining = connections.len(),
            "中继优雅退出等待连接收尾超时，强制中止剩余连接"
        );
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
    Ok(())
}

async fn write_http_and_close(stream: &mut TcpStream, resp: &[u8], deadline: Instant) {
    let _ = tokio::time::timeout_at(deadline, async {
        if stream.write_all(resp).await.is_ok() {
            let _ = stream.shutdown().await;
        }
    })
    .await;
}

/// 在紧凑超时内吸收剩余 HTTP 请求头并回写非 WS 短响应，同时即时响应优雅停机信号。
async fn reply_http_non_ws(
    stream: &mut TcpStream,
    prefix: &[u8],
    resp: &[u8],
    budget: Duration,
    handshake_deadline: Instant,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let deadline = handshake_deadline.min(Instant::now() + budget);
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown_rx) => {}
        () = async {
            drain_request_headers(stream, prefix, deadline).await;
            write_http_and_close(stream, resp, deadline).await;
        } => {}
    }
}

async fn handle_tcp(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<RelayState>,
    req_line_permit: OwnedSemaphorePermit,
    raw_ip_permit: Option<RawHandshakePermit>,
) -> Result<(), String> {
    let mut shutdown_rx = state.shutdown.subscribe();
    configure_tcp_keepalive(&stream);
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let (mut prefix, line) = tokio::select! {
        biased;
        () = wait_shutdown(&mut shutdown_rx) => return Ok(()),
        res = read_request_line(&mut stream, REQUEST_LINE_TIMEOUT) => res?,
    };

    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    // `/health`、`400`、`503` 均在持有 `req_line_permit` 下完成紧凑排空与回写，封堵无并发上限绕过。
    if matches!(method, "GET" | "HEAD") && (target == "/health" || target.starts_with("/health?")) {
        let resp: &[u8] = if method == "HEAD" {
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n"
        } else {
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
        };
        reply_http_non_ws(
            &mut stream,
            &prefix,
            resp,
            HTTP_SHORT_REPLY_TIMEOUT,
            handshake_deadline,
            &mut shutdown_rx,
        )
        .await;
        return Ok(());
    }
    // 仅接受 origin-form 路径（以 `/` 开头），拦截 `GET http://host/hub` 绕过控制通道帧限额。
    if !target.starts_with('/') {
        reply_http_non_ws(
            &mut stream,
            &prefix,
            b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n",
            HTTP_SHORT_REPLY_TIMEOUT,
            handshake_deadline,
            &mut shutdown_rx,
        )
        .await;
        return Err("拒绝非 origin-form 请求目标".to_owned());
    }

    let is_hub_route = target == "/hub" || target.starts_with("/hub?");
    let is_bridge_route = target == "/bridge" || target.starts_with("/bridge?");
    let is_hub_family = is_hub_route || is_bridge_route;
    if is_hub_family {
        pre_auth_hub_family(
            &mut stream,
            peer,
            &state,
            &mut prefix,
            handshake_deadline,
            &mut shutdown_rx,
        )
        .await?;
    }
    let pre_pool = if is_hub_family {
        &state.hub_pre_handshake_slots
    } else {
        &state.link_pre_handshake_slots
    };
    let Ok(handshake_permit) = Arc::clone(pre_pool).try_acquire_owned() else {
        warn!(peer = %peer, hub_family = is_hub_family, "路由预握手配额池已满，拒绝新连接");
        reply_http_non_ws(
            &mut stream,
            &prefix,
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
            OVERLOAD_REPLY_TIMEOUT,
            handshake_deadline,
            &mut shutdown_rx,
        )
        .await;
        return Err("路由预握手配额池已满".to_owned());
    };
    // 已安全交接至路由专属预握手配额池，立即归还首行快读槽。
    drop(req_line_permit);

    let ws_cfg = if is_hub_route {
        control_ws_config()
    } else {
        relay_ws_config()
    };
    let init_budget = PRE_BRIDGE_READ_LIMIT.saturating_sub(prefix.len());
    let (limited, read_budget) = LimitedStream::new(stream, init_budget);
    let prefixed = PrefixedStream::new(prefix, limited);
    let (gated, gate_handle) = if is_hub_route {
        (
            FrameGate::control(
                prefixed,
                CONTROL_WS_MESSAGE_BYTES,
                MAX_CONTROL_MESSAGE_FRAGMENTS,
            ),
            None,
        )
    } else {
        let (gate, handle) = FrameGate::data(
            prefixed,
            state.inflight_quota.clone(),
            MAX_WS_FRAME_BYTES,
            MAX_WS_MESSAGE_BYTES,
        );
        (gate, Some(handle))
    };

    let mut chosen_route = None;
    let ws = tokio::select! {
        biased;
        () = wait_shutdown(&mut shutdown_rx) => return Ok(()),
        res = tokio::time::timeout_at(
            handshake_deadline,
            tokio_tungstenite::accept_hdr_async_with_config(
                gated,
                |req: &Request, resp: Response| {
                    let path = req.uri().path();
                    if is_hub_route != (path == "/hub") || is_bridge_route != (path == "/bridge") {
                        return Err(http_reply(StatusCode::BAD_REQUEST, "route mismatch"));
                    }
                    // 所有 WebSocket 路由（含匿名模式下的 /hub 与 /bridge）一律拒绝浏览器 Origin，防 CSWSH。
                    if req.headers().contains_key(ORIGIN) {
                        return Err(http_reply(StatusCode::FORBIDDEN, "origin forbidden"));
                    }
                    let params = parse_query(req.uri().query().unwrap_or(""));
                    let client_ip = resolve_client_ip(
                        peer.ip(),
                        req,
                        &state.trusted_proxies,
                        state.client_ip_header,
                    );
                    chosen_route = Some(match path {
                        "/hub" | "/bridge" => {
                            if state.token.is_some() && state.ip_guard.is_auth_blocked(client_ip) {
                                return Err(http_reply(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
                            }
                            if let Err(err) = check_token(state.token.as_deref(), bearer_token(req)) {
                                state.ip_guard.record_auth_fail(client_ip);
                                return Err(err);
                            }
                            if is_hub_route {
                                let node_id = require_param(&params, "node_id")?;
                                let slot = match Arc::clone(&state.hub_control_slots)
                                    .try_acquire_owned()
                                {
                                    Ok(s) => Some(s),
                                    Err(_) if state.lock_hubs().contains_key(&node_id) => None,
                                    Err(_) => {
                                        return Err(http_reply(
                                            StatusCode::SERVICE_UNAVAILABLE,
                                            "hub busy",
                                        ));
                                    }
                                };
                                Route::Hub { node_id, slot }
                            } else {
                                let conn_id = require_param(&params, "conn_id")?;
                                let slot = Arc::clone(&state.bridge_slots)
                                    .try_acquire_owned()
                                    .map_err(|_| {
                                        http_reply(StatusCode::SERVICE_UNAVAILABLE, "hub busy")
                                    })?;
                                Route::Bridge { conn_id, slot }
                            }
                        }
                        "/link" => {
                            let node_id = require_param(&params, "node_id")?;
                            let slot = Arc::clone(&state.link_slots)
                                .try_acquire_owned()
                                .map_err(|_| {
                                    http_reply(StatusCode::SERVICE_UNAVAILABLE, "links busy")
                                })?;
                            let ip_permit = state
                                .ip_guard
                                .try_enter_link(client_ip)
                                .map_err(|msg| http_reply(StatusCode::TOO_MANY_REQUESTS, msg))?;
                            Route::Link {
                                node_id,
                                ip_permit,
                                slot,
                            }
                        }
                        _ => return Err(http_reply(StatusCode::NOT_FOUND, "not found")),
                    });
                    Ok(resp)
                },
                Some(ws_cfg),
            ),
        ) => res
            .map_err(|_| "WebSocket 握手超时".to_owned())?
            .map_err(|e| format!("WebSocket 握手失败: {e}"))?,
    };

    // 握手与路由归类完成，立即释放预握手槽位，避免已建链连接占用预握手并发配额。
    drop(handshake_permit);
    drop(raw_ip_permit);

    let route = chosen_route.ok_or("缺少中继路由")?;
    match route {
        Route::Hub { node_id, slot } => {
            read_budget.store(usize::MAX, Ordering::Release);
            handle_hub(ws, node_id, slot, state).await
        }
        Route::Link {
            node_id,
            ip_permit,
            slot: _permit,
        } => {
            let link_gate = gate_handle.ok_or("缺少 Link 帧配额句柄")?;
            handle_link(ws, link_gate, read_budget, ip_permit, node_id, state).await
        }
        Route::Bridge { conn_id, slot } => {
            let hub_gate = gate_handle.ok_or("缺少 Bridge 帧配额句柄")?;
            read_budget.store(usize::MAX, Ordering::Release);
            handle_bridge(ws, hub_gate, conn_id, state, slot).await
        }
    }
}

#[cfg(test)]
#[path = "relay_lifecycle_tests.rs"]
mod lifecycle_tests;
#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
