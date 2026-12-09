//! 极简 WSS 盲转中继核心实现。
//!
//! 路径约定：
//! - `GET /health`：健康检查（返回 HTTP 200）。
//! - `WS  /hub?node_id=<id>[&token=<secret>]`：Hub 长连接控制通道，接收新连接通知。
//! - `WS  /link?node_id=<id>`：Link 发起远端接入，等待 Hub 建桥后透明转发密文。
//! - `WS  /bridge?conn_id=<id>[&token=<secret>]`：Hub 按通知建立单次桥接通道。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// 等待 Hub 建桥的超时时间。
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
/// WebSocket HTTP 升级握手超时时间，防 Slowloris 占满文件描述符。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// accept 遇瞬时错误（如 EMFILE）时的退避等待时间。
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
/// 控制通道保活心跳间隔。
const PING_INTERVAL: Duration = Duration::from_secs(25);
/// 中继单次写帧超时，防止半开 TCP 写满后永久卡死协程。
const RELAY_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// 已建桥连接最长静默空闲时长，避免僵尸双向转发常驻泄漏。
const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// 中继单进程最大并发 TCP 连接数。
const MAX_RELAY_CONNS: usize = 1024;
/// 单个 Hub 控制通道待发通知队列上限。
const HUB_NOTICE_QUEUE: usize = 64;
/// 全局与单 Hub 待配对桥接槽位上限，防止未认证 `/link` 放大打爆受害 Hub。
const MAX_PENDING_GLOBAL: usize = 256;
const MAX_PENDING_PER_HUB: usize = 32;
/// 中继单帧上限（覆盖 32 MiB 明文与 Noise 分片开销）。
const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;

fn relay_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg
}

type WsStream = WebSocketStream<TcpStream>;

/// 中继运行配置。
#[derive(Debug, Clone, Default)]
pub struct RelayConfig {
    /// 可选 Hub 注册口令；设置后 `/hub` 与 `/bridge` 必须携带相同 `token`。
    pub token: Option<String>,
}

/// 发往 Hub 控制通道的新连接通知。
#[derive(Serialize)]
struct AcceptNotice {
    #[serde(rename = "type")]
    kind: &'static str,
    conn_id: String,
}

struct HubEntry {
    generation: u64,
    tx: mpsc::Sender<String>,
}

struct PendingBridge {
    node_id: String,
    tx: oneshot::Sender<(WsStream, OwnedSemaphorePermit)>,
}

struct RelayState {
    token: Option<String>,
    next_gen: AtomicU64,
    hubs: Mutex<HashMap<String, HubEntry>>,
    pending: Mutex<HashMap<String, PendingBridge>>,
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
        next_gen: AtomicU64::new(1),
        hubs: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
    });
    let conns = Arc::new(Semaphore::new(MAX_RELAY_CONNS));

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "中继 accept 遇瞬时错误，退避后继续监听");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&conns).try_acquire_owned() else {
            warn!(peer = %peer, "中继并发连接数已达上限，拒绝新连接");
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_tcp(stream, state, permit).await {
                debug!(peer = %peer, error = %err, "中继连接结束");
            }
        });
    }
}

async fn handle_tcp(
    mut stream: TcpStream,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    // 先窥视首行：普通 HTTP `GET /health` 直接返回 200 OK，避免进入 WS 升级头强校验报 400。
    let mut head = [0u8; 64];
    let peeked = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut head))
        .await
        .map_err(|_| "首包读取超时".to_owned())?
        .map_err(|e| format!("读取请求首行失败: {e}"))?;
    let head_str = std::str::from_utf8(&head[..peeked]).unwrap_or("");
    if head_str.starts_with("GET /health ")
        || head_str.starts_with("GET /health?")
        || head_str.starts_with("HEAD /health ")
    {
        // 先读出已到达的请求字节，避免关闭 socket 时因接收缓冲非空触发 TCP RST。
        let mut drain = [0u8; 1024];
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read(&mut drain)).await;
        let resp =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.write_all(resp)).await;
        let _ = stream.shutdown().await;
        return Ok(());
    }

    let mut chosen_route: Option<Route> = None;
    let expected_token = state.token.clone();

    let ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            |req: &Request, resp: Response| {
                let path = req.uri().path();
                let params = parse_query(req.uri().query().unwrap_or(""));
                let header_token = bearer_token(req);
                let provided = header_token.or_else(|| params.get("token").map(String::as_str));

                match path {
                    "/hub" => {
                        check_token(expected_token.as_deref(), provided)?;
                        let node_id = require_param(&params, "node_id")?;
                        chosen_route = Some(Route::Hub { node_id });
                        Ok(resp)
                    }
                    "/link" => {
                        let node_id = require_param(&params, "node_id")?;
                        chosen_route = Some(Route::Link { node_id });
                        Ok(resp)
                    }
                    "/bridge" => {
                        check_token(expected_token.as_deref(), provided)?;
                        let conn_id = require_param(&params, "conn_id")?;
                        chosen_route = Some(Route::Bridge { conn_id });
                        Ok(resp)
                    }
                    _ => Err(http_reply(StatusCode::NOT_FOUND, "not found")),
                }
            },
            Some(relay_ws_config()),
        ),
    )
    .await
    .map_err(|_| "WebSocket 握手超时".to_owned())?
    .map_err(|e| format!("WebSocket 握手失败: {e}"))?;

    match chosen_route {
        Some(Route::Hub { node_id }) => {
            let _permit = permit;
            handle_hub(ws, node_id, state).await
        }
        Some(Route::Link { node_id }) => {
            let _permit = permit;
            handle_link(ws, node_id, state).await
        }
        Some(Route::Bridge { conn_id }) => handle_bridge(ws, conn_id, state, permit).await,
        None => Ok(()),
    }
}

async fn handle_hub(ws: WsStream, node_id: String, state: Arc<RelayState>) -> Result<(), String> {
    let (tx, mut rx) = mpsc::channel::<String>(HUB_NOTICE_QUEUE);
    let generation = state.next_gen.fetch_add(1, Ordering::Relaxed);
    {
        let mut hubs = state.hubs.lock().await;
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
                    Some(Ok(Message::Ping(payload))) => {
                        awaiting_pong = false;
                        if tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.send(Message::Pong(payload)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {
                        awaiting_pong = false;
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
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let hub_tx = {
        let hubs = state.hubs.lock().await;
        hubs.get(&node_id).map(|e| e.tx.clone())
    };
    let Some(hub_tx) = hub_tx else {
        let _ = link_ws.close(None).await;
        return Err(format!("目标 Hub 未在线: {node_id}"));
    };

    let conn_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel::<(WsStream, OwnedSemaphorePermit)>();
    {
        let mut pending = state.pending.lock().await;
        let hub_pending = pending
            .values()
            .filter(|entry| entry.node_id == node_id)
            .count();
        if pending.len() >= MAX_PENDING_GLOBAL || hub_pending >= MAX_PENDING_PER_HUB {
            let _ = link_ws.close(None).await;
            return Err(format!("待建桥队列已满: {node_id}"));
        }
        pending.insert(
            conn_id.clone(),
            PendingBridge {
                node_id: node_id.clone(),
                tx,
            },
        );
    }

    let notice = serde_json::to_string(&AcceptNotice {
        kind: "accept",
        conn_id: conn_id.clone(),
    })
    .map_err(|e| format!("序列化通知失败: {e}"))?;

    if hub_tx.try_send(notice).is_err() {
        state.pending.lock().await.remove(&conn_id);
        let _ = link_ws.close(None).await;
        return Err(format!("Hub 控制通道拥塞或已关闭: {node_id}"));
    }

    let (hub_ws, _bridge_permit) = match tokio::time::timeout(BRIDGE_TIMEOUT, rx).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(_)) | Err(_) => {
            state.pending.lock().await.remove(&conn_id);
            let _ = link_ws.close(None).await;
            return Err(format!("等待 Hub 建桥超时: {conn_id}"));
        }
    };

    debug!(node_id = %node_id, conn_id = %conn_id, "中继桥接已建立");
    pipe_bidirectional(link_ws, hub_ws).await;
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

async fn pipe_bidirectional(a: WsStream, b: WsStream) {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();

    loop {
        tokio::select! {
            item = a_rx.next() => match item {
                Some(Ok(msg)) => {
                    if forward_msg(&mut b_tx, msg).await.is_err() {
                        break;
                    }
                }
                _ => break,
            },
            item = b_rx.next() => match item {
                Some(Ok(msg)) => {
                    if forward_msg(&mut a_tx, msg).await.is_err() {
                        break;
                    }
                }
                _ => break,
            },
            _ = tokio::time::sleep(BRIDGE_IDLE_TIMEOUT) => {
                debug!("中继桥接空闲超时，已自动关闭");
                break;
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), b_tx.close()).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), a_tx.close()).await;
}

async fn forward_msg<S, E>(sink: &mut S, msg: Message) -> Result<(), ()>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    match msg {
        Message::Binary(_) | Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {
            match tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.send(msg)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) | Err(_) => Err(()),
            }
        }
        Message::Close(_) => Err(()),
        Message::Frame(_) => Ok(()),
    }
}

fn bearer_token(req: &Request) -> Option<&str> {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty())
}

fn check_token(expected: Option<&str>, actual: Option<&str>) -> Result<(), ErrorResponse> {
    if let Some(secret) = expected
        && !actual.is_some_and(|candidate| ct_eq(candidate, secret))
    {
        return Err(http_reply(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    Ok(())
}

fn ct_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn require_param(params: &HashMap<String, String>, key: &str) -> Result<String, ErrorResponse> {
    match params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(val) if val.len() <= 128 => Ok(val.to_string()),
        _ => Err(http_reply(StatusCode::BAD_REQUEST, "invalid query param")),
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), percent_decode(v));
        }
    }
    map
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn http_reply(status: StatusCode, body: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(body.to_string()));
    *resp.status_mut() = status;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::connect_async;

    #[tokio::test]
    async fn relay_bridges_binary_frames_between_hub_and_link() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = serve(
                listener,
                RelayConfig {
                    token: Some("secret123".to_string()),
                },
            )
            .await;
        });

        let (mut hub_ctrl, _) =
            connect_async(format!("ws://{addr}/hub?node_id=hub-1&token=secret123"))
                .await
                .expect("hub connect");

        let link_task = tokio::spawn(async move {
            // 等待 Hub 控制连接在服务端完成注册后建立链路（无需固定 sleep）
            let mut link_ws = loop {
                match connect_async(format!("ws://{addr}/link?node_id=hub-1")).await {
                    Ok((mut ws, _)) => {
                        if ws
                            .send(Message::Binary(b"hello-from-link".to_vec().into()))
                            .await
                            .is_ok()
                        {
                            break ws;
                        }
                    }
                    Err(_) => tokio::task::yield_now().await,
                }
            };
            let reply = link_ws.next().await.expect("reply").expect("ok");
            assert_eq!(reply, Message::Binary(b"hello-from-hub".to_vec().into()));
        });

        // Hub 收到建桥通知（忽略心跳帧）后建立 /bridge 并完成双向通信
        let text = loop {
            match hub_ctrl.next().await.expect("notice").expect("ok") {
                Message::Text(t) => break t,
                Message::Ping(_) | Message::Pong(_) => continue,
                other => panic!("收到意外控制帧: {other:?}"),
            }
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("json");
        let conn_id = parsed["conn_id"].as_str().expect("conn_id");

        let (mut bridge_ws, _) = connect_async(format!(
            "ws://{addr}/bridge?conn_id={conn_id}&token=secret123"
        ))
        .await
        .expect("bridge connect");
        let from_link = bridge_ws.next().await.expect("msg").expect("ok");
        assert_eq!(
            from_link,
            Message::Binary(b"hello-from-link".to_vec().into())
        );
        bridge_ws
            .send(Message::Binary(b"hello-from-hub".to_vec().into()))
            .await
            .expect("hub send");

        link_task.await.expect("link join");
        server.abort();
    }

    #[tokio::test]
    async fn health_endpoint_replies_http_200_ok() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(serve(listener, RelayConfig::default()));

        let mut sock = TcpStream::connect(addr).await.expect("connect");
        sock.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write");
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).await.expect("read");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.ends_with("\r\n\r\nok"));
        server.abort();
    }
}
