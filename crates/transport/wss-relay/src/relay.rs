//! 极简 WSS 盲转中继核心实现。
//!
//! 路径约定：
//! - `GET /health`：健康检查（返回 HTTP 200）。
//! - `WS  /hub?node_id=<id>`（`Authorization: Bearer <secret>`）：Hub 控制通道（16 KiB 单帧上限），
//!   下行推送 `accept` 建桥通知，上行接收已认证 Hub 的 `unlock` 大帧放行指令。
//! - `WS  /link?node_id=<id>`：Link 发起远端接入（拒绝浏览器 Origin，读限额 48 KiB 直到目标 Hub 鉴权后显式 `unlock`）。
//! - `WS  /bridge?conn_id=<id>`（`Authorization: Bearer <secret>`）：Hub 按通知建立单次桥接通道。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::ORIGIN;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::guard::{
    IpConnPermit, IpGuard, LimitedStream, PRE_BRIDGE_READ_LIMIT, PrefixedStream,
    RawHandshakePermit, UnauthLease, bearer_token, check_token, http_reply, parse_query,
    read_request_line, require_param, resolve_client_ip,
};
use crate::pipe::{
    MAX_WS_FRAME_BYTES, RELAY_WRITE_TIMEOUT, WsStream, close_quietly, forward_msg,
    pipe_bidirectional,
};

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
const PING_INTERVAL: Duration = Duration::from_secs(25);
/// 三类并发槽彻底隔离：预握手（256）、未认证/已认证 `/link`（640）、已认证 `/hub` + `/bridge`（384）。
const MAX_PRE_HANDSHAKE_CONNS: usize = 256;
const MAX_LINK_CONNS: usize = 640;
const MAX_HUB_BRIDGE_CONNS: usize = 384;
const HUB_NOTICE_QUEUE: usize = 64;
const MAX_PENDING_GLOBAL: usize = 256;
const MAX_PENDING_PER_HUB: usize = 32;
/// 单消息上限（36 MiB），单帧上限硬锁 64 KiB（防 14 字节帧头触发 36 MiB 堆分配）。
const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;
const CONTROL_WS_MESSAGE_BYTES: usize = 16 * 1024;

fn relay_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    cfg.max_write_buffer_size = MAX_WS_MESSAGE_BYTES;
    cfg
}

fn control_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.write_buffer_size = 16 * 1024;
    cfg.max_write_buffer_size = 64 * 1024;
    cfg
}

/// 中继运行配置。
#[derive(Debug, Clone, Default)]
pub struct RelayConfig {
    /// 可选 Hub 注册口令；设置后 `/hub` 与 `/bridge` 必须经 `Authorization: Bearer` 校验。
    pub token: Option<String>,
    /// 除本机回环外可信反向代理 IP 列表（仅对可信反代信任 `X-Forwarded-For` / `X-Real-IP`）。
    pub trusted_proxies: Vec<IpAddr>,
}

#[derive(Serialize)]
struct AcceptNotice {
    #[serde(rename = "type")]
    kind: &'static str,
    conn_id: String,
}

#[derive(Deserialize)]
struct HubCommand {
    #[serde(rename = "type")]
    kind: String,
    conn_id: Option<String>,
}

struct HubEntry {
    generation: u64,
    tx: mpsc::Sender<String>,
}

struct PendingBridge {
    node_id: String,
    tx: oneshot::Sender<(WsStream, OwnedSemaphorePermit)>,
}

struct ActiveLink {
    node_id: String,
    budget: Arc<AtomicUsize>,
    unauth: UnauthLease,
}

struct RelayState {
    token: Option<String>,
    trusted_proxies: Vec<IpAddr>,
    next_gen: AtomicU64,
    hubs: Mutex<HashMap<String, HubEntry>>,
    pending: Mutex<HashMap<String, PendingBridge>>,
    active_links: Mutex<HashMap<String, ActiveLink>>,
    link_slots: Arc<Semaphore>,
    hub_slots: Arc<Semaphore>,
    ip_guard: Arc<IpGuard>,
}

enum Route {
    Hub { node_id: String },
    Link { node_id: String },
    Bridge { conn_id: String },
}

/// 在已绑定的 TCP 监听器上运行中继服务，直到任务被取消。
pub async fn serve(listener: TcpListener, config: RelayConfig) -> std::io::Result<()> {
    let state = Arc::new(RelayState {
        token: config.token.filter(|t| !t.trim().is_empty()),
        trusted_proxies: config.trusted_proxies,
        next_gen: AtomicU64::new(1),
        hubs: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        active_links: Mutex::new(HashMap::new()),
        link_slots: Arc::new(Semaphore::new(MAX_LINK_CONNS)),
        hub_slots: Arc::new(Semaphore::new(MAX_HUB_BRIDGE_CONNS)),
        ip_guard: Arc::new(IpGuard::default()),
    });
    let pre_handshake_slots = Arc::new(Semaphore::new(MAX_PRE_HANDSHAKE_CONNS));

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "中继 accept 遇瞬时错误，退避后继续监听");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                continue;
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
        tokio::spawn(async move {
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
    let _ = stream.set_nodelay(true);
    let handshake_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let remain = handshake_deadline.saturating_duration_since(tokio::time::Instant::now());
    let (prefix, line) = read_request_line(&mut stream, remain).await?;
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

    let mut chosen_route: Option<Route> = None;
    let mut ip_permit: Option<IpConnPermit> = None;
    let mut route_permit: Option<OwnedSemaphorePermit> = None;
    let state_cb = Arc::clone(&state);

    let remain = handshake_deadline.saturating_duration_since(tokio::time::Instant::now());
    let ws = tokio::time::timeout(
        remain,
        tokio_tungstenite::accept_hdr_async_with_config(
            prefixed,
            |req: &Request, resp: Response| {
                let path = req.uri().path();
                if is_hub_route != (path == "/hub") {
                    return Err(http_reply(StatusCode::BAD_REQUEST, "route mismatch"));
                }
                let params = parse_query(req.uri().query().unwrap_or(""));
                let client_ip = resolve_client_ip(peer.ip(), req, &state_cb.trusted_proxies);
                let provided = bearer_token(req);

                match path {
                    "/hub" => {
                        // 先检查暴力猜口令封禁再校验 RELAY_TOKEN，杜绝超限后仍可继续试探口令。
                        if state_cb.token.is_some() && state_cb.ip_guard.is_auth_blocked(client_ip)
                        {
                            return Err(http_reply(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
                        }
                        if let Err(err) = check_token(state_cb.token.as_deref(), provided) {
                            state_cb.ip_guard.record_auth_fail(client_ip);
                            return Err(err);
                        }
                        let node_id = require_param(&params, "node_id")?;
                        let slot = Arc::clone(&state_cb.hub_slots)
                            .try_acquire_owned()
                            .map_err(|_| http_reply(StatusCode::SERVICE_UNAVAILABLE, "hub busy"))?;
                        route_permit = Some(slot);
                        chosen_route = Some(Route::Hub { node_id });
                        Ok(resp)
                    }
                    "/link" => {
                        if req.headers().contains_key(ORIGIN) {
                            return Err(http_reply(StatusCode::FORBIDDEN, "origin forbidden"));
                        }
                        let node_id = require_param(&params, "node_id")?;
                        let slot = Arc::clone(&state_cb.link_slots)
                            .try_acquire_owned()
                            .map_err(|_| {
                                http_reply(StatusCode::SERVICE_UNAVAILABLE, "links busy")
                            })?;
                        let ip_p = state_cb
                            .ip_guard
                            .try_enter_link(client_ip)
                            .map_err(|msg| http_reply(StatusCode::TOO_MANY_REQUESTS, msg))?;
                        route_permit = Some(slot);
                        ip_permit = Some(ip_p);
                        chosen_route = Some(Route::Link { node_id });
                        Ok(resp)
                    }
                    "/bridge" => {
                        if state_cb.token.is_some() && state_cb.ip_guard.is_auth_blocked(client_ip)
                        {
                            return Err(http_reply(StatusCode::TOO_MANY_REQUESTS, "rate limited"));
                        }
                        if let Err(err) = check_token(state_cb.token.as_deref(), provided) {
                            state_cb.ip_guard.record_auth_fail(client_ip);
                            return Err(err);
                        }
                        let conn_id = require_param(&params, "conn_id")?;
                        let slot = Arc::clone(&state_cb.hub_slots)
                            .try_acquire_owned()
                            .map_err(|_| http_reply(StatusCode::SERVICE_UNAVAILABLE, "hub busy"))?;
                        route_permit = Some(slot);
                        chosen_route = Some(Route::Bridge { conn_id });
                        Ok(resp)
                    }
                    _ => Err(http_reply(StatusCode::NOT_FOUND, "not found")),
                }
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

    let Some(permit) = route_permit else {
        return Ok(());
    };
    match chosen_route {
        Some(Route::Hub { node_id }) => {
            read_budget.store(usize::MAX, Ordering::Release);
            let _permit = permit;
            handle_hub(ws, node_id, state).await
        }
        Some(Route::Link { node_id }) => {
            let Some(ip_p) = ip_permit else {
                return Ok(());
            };
            let _permit = permit;
            handle_link(ws, read_budget, ip_p, node_id, state).await
        }
        Some(Route::Bridge { conn_id }) => {
            read_budget.store(usize::MAX, Ordering::Release);
            handle_bridge(ws, conn_id, state, permit).await
        }
        None => Ok(()),
    }
}

async fn handle_hub(ws: WsStream, node_id: String, state: Arc<RelayState>) -> Result<(), String> {
    let (tx, mut rx) = mpsc::channel::<String>(HUB_NOTICE_QUEUE);
    let generation = state.next_gen.fetch_add(1, Ordering::Relaxed);
    {
        let mut hubs = state.hubs.lock().await;
        if hubs.contains_key(&node_id) {
            warn!(node_id = %node_id, "同 node_id 新 Hub 控制连接接入，将替换旧连接");
        }
        hubs.insert(node_id.clone(), HubEntry { generation, tx });
    }
    info!(node_id = %node_id, "Hub 已接入中继");

    let (mut sink, mut stream) = ws.split();
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut awaiting_pong = false;
    loop {
        tokio::select! {
            maybe_notice = rx.recv() => {
                let Some(text) = maybe_notice else { break; };
                if tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.send(Message::Text(text.into())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ = ticker.tick() => {
                if awaiting_pong {
                    debug!(node_id = %node_id, "Hub 控制连接 Pong 超时，强制踢出死连接");
                    break;
                }
                if tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.send(Message::Ping(Vec::new().into())))
                    .await
                    .is_err()
                {
                    break;
                }
                awaiting_pong = true;
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Ping(_))) => {
                        awaiting_pong = false;
                        if tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.flush())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => awaiting_pong = false,
                    Some(Ok(Message::Text(ref t))) if t.len() <= CONTROL_WS_MESSAGE_BYTES => {
                        awaiting_pong = false;
                        if let Ok(cmd) = serde_json::from_str::<HubCommand>(t)
                            && cmd.kind == "unlock"
                            && let Some(cid) = cmd.conn_id
                        {
                            let links = state.active_links.lock().await;
                            if let Some(active) = links.get(&cid)
                                && active.node_id == node_id
                            {
                                active.budget.store(usize::MAX, Ordering::Release);
                                active.unauth.release();
                            }
                        }
                    }
                    Some(Ok(Message::Binary(ref b))) if b.len() <= CONTROL_WS_MESSAGE_BYTES => {
                        awaiting_pong = false;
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

    let mut hubs = state.hubs.lock().await;
    if hubs
        .get(&node_id)
        .is_some_and(|entry| entry.generation == generation)
    {
        hubs.remove(&node_id);
        info!(node_id = %node_id, "Hub 已断开中继");
    }
    Ok(())
}

async fn handle_link(
    mut link_ws: WsStream,
    link_budget: Arc<AtomicUsize>,
    ip_permit: IpConnPermit,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let hub_tx = {
        let hubs = state.hubs.lock().await;
        hubs.get(&node_id).map(|e| e.tx.clone())
    };
    let Some(hub_tx) = hub_tx else {
        close_quietly(&mut link_ws).await;
        return Err(format!("目标 Hub 未在线: {node_id}"));
    };

    let conn_id = Uuid::new_v4().to_string();
    let (tx, mut rx) = oneshot::channel::<(WsStream, OwnedSemaphorePermit)>();
    let queued = {
        let mut pending = state.pending.lock().await;
        let hub_pending = pending
            .values()
            .filter(|entry| entry.node_id == node_id)
            .count();
        if pending.len() >= MAX_PENDING_GLOBAL || hub_pending >= MAX_PENDING_PER_HUB {
            false
        } else {
            pending.insert(
                conn_id.clone(),
                PendingBridge {
                    node_id: node_id.clone(),
                    tx,
                },
            );
            true
        }
    };
    if !queued {
        close_quietly(&mut link_ws).await;
        return Err(format!("待建桥队列已满: {node_id}"));
    }

    let notice = serde_json::to_string(&AcceptNotice {
        kind: "accept",
        conn_id: conn_id.clone(),
    })
    .map_err(|e| format!("序列化通知失败: {e}"))?;

    // 在发出 AcceptNotice 前即登记 active_links，彻底消除早到的 unlock 通知被丢弃的竞态窗口。
    state.active_links.lock().await.insert(
        conn_id.clone(),
        ActiveLink {
            node_id: node_id.clone(),
            budget: link_budget,
            unauth: ip_permit.unauth_lease(),
        },
    );

    if hub_tx.try_send(notice).is_err() {
        state.pending.lock().await.remove(&conn_id);
        state.active_links.lock().await.remove(&conn_id);
        close_quietly(&mut link_ws).await;
        return Err(format!("Hub 控制通道拥塞或已关闭: {node_id}"));
    }

    let (hub_ws, _bridge_permit) = {
        let deadline = tokio::time::sleep(BRIDGE_TIMEOUT);
        tokio::pin!(deadline);
        let mut buffered_early = Vec::<Message>::new();
        let bridged = loop {
            tokio::select! {
                res = &mut rx => break res.ok(),
                _ = &mut deadline => break None,
                early = link_ws.next() => {
                    match early {
                        Some(Ok(msg @ (Message::Binary(_) | Message::Text(_))))
                            if buffered_early.len() < 4 =>
                        {
                            buffered_early.push(msg);
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                        _ => break None,
                    }
                }
            }
        };
        let Some((mut hub_ws, bp)) = bridged else {
            state.pending.lock().await.remove(&conn_id);
            state.active_links.lock().await.remove(&conn_id);
            close_quietly(&mut link_ws).await;
            return Err(format!("等待 Hub 建桥超时或 Link 提前断开: {conn_id}"));
        };
        for msg in buffered_early {
            if forward_msg(&mut hub_ws, msg).await.is_err() {
                state.active_links.lock().await.remove(&conn_id);
                close_quietly(&mut link_ws).await;
                close_quietly(&mut hub_ws).await;
                return Err(format!("转发早期帧失败: {conn_id}"));
            }
        }
        (hub_ws, bp)
    };

    debug!(node_id = %node_id, conn_id = %conn_id, "中继桥接已建立");
    pipe_bidirectional(link_ws, hub_ws).await;
    state.active_links.lock().await.remove(&conn_id);
    drop(ip_permit);
    Ok(())
}

async fn handle_bridge(
    ws: WsStream,
    conn_id: String,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) -> Result<(), String> {
    let waiter = state.pending.lock().await.remove(&conn_id);
    match waiter {
        Some(pending) => {
            if pending.tx.send((ws, permit)).is_err() {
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
