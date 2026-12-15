//! 极简 WSS 盲转中继核心实现。
//!
//! 路径约定：
//! - `GET /health`：健康检查（返回 HTTP 200）。
//! - `WS  /hub?node_id=<id>`（`Authorization: Bearer <secret>`）：Hub 控制通道（16 KiB 单帧上限），
//!   下行推送 `accept` 建桥通知，收到 Hub 的 `unlock` 后返回 `unlock_ack` 大帧放行回执。
//! - `WS  /link?node_id=<id>`：Link 发起远端接入（拒绝浏览器 Origin，读限额 48 KiB 直到目标 Hub 鉴权后显式 `unlock`）。
//! - `WS  /bridge?conn_id=<id>`（`Authorization: Bearer <secret>`）：Hub 按通知建立单次桥接通道。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{
    CONTROL_WS_MESSAGE_BYTES, HubCommand, RelayControlNotice, WS_WRITE_TIMEOUT, accept_tcp,
    configure_tcp_keepalive, control_ws_config, ws_config as relay_ws_config,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::ORIGIN;
use tracing::{Instrument, debug, debug_span, info, warn};
use uuid::Uuid;

use crate::guard::{
    IpConnPermit, IpGuard, LimitedStream, PRE_BRIDGE_READ_LIMIT, PrefixedStream,
    RawHandshakePermit, UnauthLease, bearer_token, check_token, http_reply, parse_query,
    read_request_line, require_param, resolve_client_ip,
};
use crate::pipe::{WsStream, close_ws, pipe_bidirectional};

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// 允许连续错失 3 次 Pong（第 4 个心跳周期触发，约 80 秒）再判定失活，避免单次网络抖动误踢健康 Hub。
const MAX_MISSED_PONGS: u8 = 3;
/// 三类并发槽彻底隔离：预握手（256）、未认证/已认证 `/link`（640）、已认证 `/hub` + `/bridge`（384）。
const MAX_PRE_HANDSHAKE_CONNS: usize = 256;
const MAX_LINK_CONNS: usize = 640;
const MAX_HUB_BRIDGE_CONNS: usize = 384;
const HUB_NOTICE_QUEUE: usize = 64;
const MAX_PENDING_GLOBAL: usize = 256;
const MAX_PENDING_PER_HUB: usize = 32;

/// 中继运行配置。
#[derive(Debug, Clone, Default)]
pub struct RelayConfig {
    /// 可选 Hub 注册口令；设置后 `/hub` 与 `/bridge` 必须经 `Authorization: Bearer` 校验。
    pub token: Option<String>,
    /// 除本机回环外可信反向代理 IP 列表（仅对可信反代信任 `X-Forwarded-For` / `X-Real-IP`）。
    pub trusted_proxies: Vec<IpAddr>,
}

struct HubEntry {
    stop: oneshot::Sender<()>,
    tx: mpsc::Sender<String>,
}

struct ActiveLink {
    node_id: String,
    // 仅待建桥阶段持有发送端；/bridge 只可领取一次。
    waiter: Option<oneshot::Sender<(WsStream, OwnedSemaphorePermit)>>,
    budget: Arc<AtomicUsize>,
    unauth: UnauthLease,
}

struct RelayState {
    token: Option<String>,
    trusted_proxies: Vec<IpAddr>,
    hubs: Mutex<HashMap<String, HubEntry>>,
    active_links: Mutex<HashMap<String, ActiveLink>>,
    link_slots: Arc<Semaphore>,
    hub_slots: Arc<Semaphore>,
    ip_guard: Arc<IpGuard>,
}

enum Route {
    Hub {
        node_id: String,
    },
    Link {
        node_id: String,
        ip_permit: IpConnPermit,
    },
    Bridge {
        conn_id: String,
    },
}

impl RelayState {
    fn new(config: RelayConfig) -> Self {
        Self {
            token: config.token.filter(|t| !t.trim().is_empty()),
            trusted_proxies: config.trusted_proxies,
            hubs: Mutex::new(HashMap::new()),
            active_links: Mutex::new(HashMap::new()),
            link_slots: Arc::new(Semaphore::new(MAX_LINK_CONNS)),
            hub_slots: Arc::new(Semaphore::new(MAX_HUB_BRIDGE_CONNS)),
            ip_guard: Arc::new(IpGuard::default()),
        }
    }
}

/// 在已绑定的 TCP 监听器上运行中继服务，直到任务被取消。
pub async fn serve(listener: TcpListener, config: RelayConfig) -> std::io::Result<()> {
    let state = Arc::new(RelayState::new(config));
    let pre_handshake_slots = Arc::new(Semaphore::new(MAX_PRE_HANDSHAKE_CONNS));

    // 服务被取消时，JoinSet 随之释放并中止所有仍在握手、等待建桥或转发的任务。
    let mut connections = JoinSet::new();
    loop {
        let accept = accept_tcp(&listener);
        tokio::pin!(accept);
        let (stream, peer) = loop {
            tokio::select! {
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
        let Ok(handshake_permit) = Arc::clone(&pre_handshake_slots).try_acquire_owned() else {
            warn!(peer = %peer, "中继预握手队列已满，拒绝新连接");
            continue;
        };
        let state = Arc::clone(&state);
        connections.spawn(async move {
            if let Err(err) = handle_tcp(stream, peer, state, handshake_permit, raw_ip_permit).await
            {
                debug!(peer = %peer, error = %err, "中继连接结束");
            }
        });
    }
}

async fn handle_tcp(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<RelayState>,
    handshake_permit: OwnedSemaphorePermit,
    raw_ip_permit: Option<RawHandshakePermit>,
) -> Result<(), String> {
    configure_tcp_keepalive(&stream);
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let (prefix, line) = read_request_line(&mut stream, HANDSHAKE_TIMEOUT).await?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if matches!(method, "GET" | "HEAD") && (target == "/health" || target.starts_with("/health?")) {
        let resp =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(resp)).await;
        let _ = stream.shutdown().await;
        return Ok(());
    }
    // 仅接受 origin-form 路径（以 `/` 开头），拦截 `GET http://host/hub` 绕过控制通道帧限额。
    if !target.starts_with('/') {
        let resp = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(resp)).await;
        let _ = stream.shutdown().await;
        return Err("拒绝非 origin-form 请求目标".to_owned());
    }

    let is_hub_route = target == "/hub" || target.starts_with("/hub?");
    let ws_cfg = if is_hub_route {
        control_ws_config()
    } else {
        relay_ws_config()
    };
    let init_budget = PRE_BRIDGE_READ_LIMIT.saturating_sub(prefix.len());
    let (limited, read_budget) = LimitedStream::new(stream, init_budget);
    let prefixed = PrefixedStream::new(prefix, limited);

    let mut chosen_route = None;
    let ws = tokio::time::timeout_at(
        handshake_deadline,
        tokio_tungstenite::accept_hdr_async_with_config(
            prefixed,
            |req: &Request, resp: Response| {
                let path = req.uri().path();
                if is_hub_route != (path == "/hub") {
                    return Err(http_reply(StatusCode::BAD_REQUEST, "route mismatch"));
                }
                let params = parse_query(req.uri().query().unwrap_or(""));
                let client_ip = resolve_client_ip(peer.ip(), req, &state.trusted_proxies);
                chosen_route = Some(match path {
                    "/hub" | "/bridge" => {
                        // 两条 Hub 路径共用鉴权、限流和并发槽，先检查封禁再校验口令。
                        if state.token.is_some() && state.ip_guard.is_auth_blocked(client_ip) {
                            return Err(http_reply(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
                        }
                        if let Err(err) = check_token(state.token.as_deref(), bearer_token(req)) {
                            state.ip_guard.record_auth_fail(client_ip);
                            return Err(err);
                        }
                        let route = if is_hub_route {
                            Route::Hub {
                                node_id: require_param(&params, "node_id")?,
                            }
                        } else {
                            Route::Bridge {
                                conn_id: require_param(&params, "conn_id")?,
                            }
                        };
                        let slot = Arc::clone(&state.hub_slots)
                            .try_acquire_owned()
                            .map_err(|_| http_reply(StatusCode::SERVICE_UNAVAILABLE, "hub busy"))?;
                        (route, slot)
                    }
                    "/link" => {
                        if req.headers().contains_key(ORIGIN) {
                            return Err(http_reply(StatusCode::FORBIDDEN, "origin forbidden"));
                        }
                        let node_id = require_param(&params, "node_id")?;
                        let slot =
                            Arc::clone(&state.link_slots)
                                .try_acquire_owned()
                                .map_err(|_| {
                                    http_reply(StatusCode::SERVICE_UNAVAILABLE, "links busy")
                                })?;
                        let ip_permit = state
                            .ip_guard
                            .try_enter_link(client_ip)
                            .map_err(|msg| http_reply(StatusCode::TOO_MANY_REQUESTS, msg))?;
                        (Route::Link { node_id, ip_permit }, slot)
                    }
                    _ => return Err(http_reply(StatusCode::NOT_FOUND, "not found")),
                });
                Ok(resp)
            },
            Some(ws_cfg),
        ),
    )
    .await
    .map_err(|_| "WebSocket 握手超时".to_owned())?
    .map_err(|e| format!("WebSocket 握手失败: {e}"))?;

    // 握手与路由归类完成，立即释放预握手槽位，避免已建链连接占用预握手并发配额。
    drop(handshake_permit);
    drop(raw_ip_permit);

    let (route, permit) = chosen_route.ok_or("缺少中继路由")?;
    match route {
        Route::Hub { node_id } => {
            read_budget.store(usize::MAX, Ordering::Release);
            handle_hub(ws, node_id, state).await
        }
        Route::Link { node_id, ip_permit } => {
            handle_link(ws, read_budget, ip_permit, node_id, state).await
        }
        Route::Bridge { conn_id } => {
            read_budget.store(usize::MAX, Ordering::Release);
            handle_bridge(ws, conn_id, state, permit).await
        }
    }
}

/// 只有限时内写入成功才保留在线状态；即时写错和超时都必须进入同一清理路径。
async fn control_write<E>(write: impl Future<Output = Result<(), E>>) -> bool {
    matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, write).await,
        Ok(Ok(()))
    )
}

async fn handle_hub<S: AsyncRead + AsyncWrite + Unpin>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel(HUB_NOTICE_QUEUE);
    let owner = tx.downgrade();
    let (stop, replaced) = oneshot::channel();
    if let Some(old) = state
        .hubs
        .lock()
        .await
        .insert(node_id.clone(), HubEntry { tx, stop })
    {
        let _ = old.stop.send(());
        warn!(%node_id, "同 node_id 新 Hub 已替换旧控制连接");
    }
    info!(%node_id, "Hub 已接入中继");

    // 替换信号也能打断正在等待的控制写入，独立的数据桥不受影响。
    tokio::select! {
        biased;
        _ = replaced => return Ok(()),
        _ = hub_control(ws, &node_id, &state, rx) => {}
    }
    let mut hubs = state.hubs.lock().await;
    if let Some(owner) = owner.upgrade()
        && hubs
            .get(&node_id)
            .is_some_and(|entry| owner.same_channel(&entry.tx))
    {
        hubs.remove(&node_id);
        info!(%node_id, "Hub 已断开中继");
    }
    Ok(())
}

async fn hub_control<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: &str,
    state: &RelayState,
    mut rx: mpsc::Receiver<String>,
) {
    let mut ticker = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut missed_pongs: u8 = 0;
    loop {
        tokio::select! {
            maybe_notice = rx.recv() => {
                let Some(text) = maybe_notice else { break; };
                if !control_write(ws.send(Message::Text(text.into()))).await {
                    break;
                }
            }
            _ = ticker.tick() => {
                if missed_pongs >= MAX_MISSED_PONGS {
                    debug!(node_id = %node_id, missed_pongs, "Hub 控制连接连续 Pong 超时，强制踢出死连接");
                    break;
                }
                if !control_write(ws.send(Message::Ping(Vec::new().into()))).await {
                    break;
                }
                missed_pongs = missed_pongs.saturating_add(1);
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Ping(_))) => {
                        missed_pongs = 0;
                        if !control_write(ws.flush()).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => missed_pongs = 0,
                    Some(Ok(Message::Text(ref t))) if t.len() <= CONTROL_WS_MESSAGE_BYTES => {
                        missed_pongs = 0;
                        if let Ok(HubCommand::Unlock { conn_id }) = serde_json::from_str(t) {
                            let ok = {
                                let links = state.active_links.lock().await;
                                if let Some(active) = links.get(&conn_id)
                                    && active.node_id == node_id
                                {
                                    active.budget.store(usize::MAX, Ordering::Release);
                                    active.unauth.release();
                                    true
                                } else {
                                    false
                                }
                            };
                            let ack = RelayControlNotice::UnlockAck { conn_id, ok };
                            let Ok(text) = serde_json::to_string(&ack) else { break; };
                            if !control_write(ws.send(Message::Text(text.into()))).await {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(ref b))) if b.len() <= CONTROL_WS_MESSAGE_BYTES => {
                        missed_pongs = 0;
                    }
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                        warn!(node_id = %node_id, "Hub 控制连接收到超限帧，断开");
                        break;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }
}

async fn handle_link(
    mut link_ws: WsStream,
    link_budget: Arc<AtomicUsize>,
    ip_permit: IpConnPermit,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let conn_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let active = ActiveLink {
        node_id: node_id.clone(),
        waiter: Some(tx),
        budget: link_budget,
        unauth: ip_permit.unauth_lease(),
    };
    let result = async {
        let notice = serde_json::to_string(&RelayControlNotice::Accept {
            conn_id: conn_id.clone(),
        })
        .map_err(|e| format!("序列化通知失败: {e}"))?;
        // 必须先登记再通知，避免早到的 unlock 丢失。建桥与放行共用同一条连接记录。
        {
            let mut links = state.active_links.lock().await;
            let pending = links.values().filter(|entry| entry.waiter.is_some());
            if pending.clone().count() >= MAX_PENDING_GLOBAL
                || pending.filter(|entry| entry.node_id == node_id).count() >= MAX_PENDING_PER_HUB
            {
                return Err(format!("待建桥队列已满: {node_id}"));
            }
            links.insert(conn_id.clone(), active);
        }
        {
            let hubs = state.hubs.lock().await;
            let hub = hubs
                .get(&node_id)
                .ok_or_else(|| format!("目标 Hub 未在线: {node_id}"))?;
            hub.tx
                .try_send(notice)
                .map_err(|_| format!("Hub 控制通道拥塞或已关闭: {node_id}"))?;
        }
        wait_for_bridge(&mut link_ws, &conn_id, rx).await
    }
    .await;
    let outcome = match result {
        Ok((hub_ws, _bridge_permit, early)) => {
            let started = Instant::now();
            let short_id = &conn_id[..conn_id.len().min(8)];
            info!(%node_id, conn = short_id, "中继桥接已建立");
            let end = pipe_bidirectional(link_ws, hub_ws, early)
                .instrument(debug_span!("中继桥接", %node_id, %conn_id))
                .await;
            info!(
                %node_id,
                conn = short_id,
                duration_s = started.elapsed().as_secs(),
                reason = end.reason,
                to_link = end.to_link,
                to_hub = end.to_hub,
                "中继桥接已结束"
            );
            Ok(())
        }
        Err(err) => {
            close_ws(&mut link_ws, "link").await;
            Err(err)
        }
    };
    state.active_links.lock().await.remove(&conn_id);
    outcome
}

async fn wait_for_bridge(
    link_ws: &mut WsStream,
    conn_id: &str,
    mut rx: oneshot::Receiver<(WsStream, OwnedSemaphorePermit)>,
) -> Result<(WsStream, OwnedSemaphorePermit, Vec<Message>), String> {
    let deadline = Instant::now() + BRIDGE_TIMEOUT;
    let mut early = Vec::new();
    loop {
        tokio::select! {
            res = &mut rx => {
                let (ws, permit) = res.map_err(|_| format!("Hub 建桥取消: {conn_id}"))?;
                return Ok((ws, permit, early));
            }
            _ = sleep_until(deadline) => return Err(format!("等待 Hub 建桥超时: {conn_id}")),
            item = link_ws.next() => match item {
                Some(Ok(msg @ (Message::Binary(_) | Message::Text(_)))) if early.len() < 4 => early.push(msg),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                _ => return Err(format!("Link 提前断开或早到帧过多: {conn_id}")),
            }
        }
    }
}

async fn handle_bridge(
    ws: WsStream,
    conn_id: String,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) -> Result<(), String> {
    let waiter = state
        .active_links
        .lock()
        .await
        .get_mut(&conn_id)
        .and_then(|link| link.waiter.take());
    match waiter {
        Some(tx) => {
            if tx.send((ws, permit)).is_err() {
                warn!(conn_id = %conn_id, "Link 在桥接完成前已断开");
            }
            Ok(())
        }
        None => Err(format!("桥接编号不存在或已过期: {conn_id}")),
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
