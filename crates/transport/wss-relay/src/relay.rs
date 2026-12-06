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
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// 等待 Hub 建桥的超时时间。
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
/// 控制通道保活心跳间隔。
const PING_INTERVAL: Duration = Duration::from_secs(25);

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
    tx: mpsc::UnboundedSender<String>,
}

struct RelayState {
    token: Option<String>,
    next_gen: AtomicU64,
    hubs: Mutex<HashMap<String, HubEntry>>,
    pending: Mutex<HashMap<String, oneshot::Sender<WsStream>>>,
}

enum Route {
    Hub { node_id: String },
    Link { node_id: String },
    Bridge { conn_id: String },
}

/// 在已绑定的 TCP 监听器上运行中继服务，直到监听出错或任务被取消。
pub async fn serve(listener: TcpListener, config: RelayConfig) -> std::io::Result<()> {
    let state = Arc::new(RelayState {
        token: config.token.filter(|t| !t.trim().is_empty()),
        next_gen: AtomicU64::new(1),
        hubs: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
    });

    loop {
        let (stream, peer) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_tcp(stream, state).await {
                debug!(peer = %peer, error = %err, "中继连接结束");
            }
        });
    }
}

async fn handle_tcp(stream: TcpStream, state: Arc<RelayState>) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let mut chosen_route: Option<Route> = None;
    let expected_token = state.token.clone();

    let ws = tokio_tungstenite::accept_hdr_async(stream, |req: &Request, resp: Response| {
        let path = req.uri().path();
        let params = parse_query(req.uri().query().unwrap_or(""));

        match path {
            "/health" => Err(http_reply(StatusCode::OK, "ok")),
            "/hub" => {
                check_token(expected_token.as_deref(), params.get("token"))?;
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
                check_token(expected_token.as_deref(), params.get("token"))?;
                let conn_id = require_param(&params, "conn_id")?;
                chosen_route = Some(Route::Bridge { conn_id });
                Ok(resp)
            }
            _ => Err(http_reply(StatusCode::NOT_FOUND, "not found")),
        }
    })
    .await
    .map_err(|e| format!("WebSocket 握手失败: {e}"))?;

    match chosen_route {
        Some(Route::Hub { node_id }) => handle_hub(ws, node_id, state).await,
        Some(Route::Link { node_id }) => handle_link(ws, node_id, state).await,
        Some(Route::Bridge { conn_id }) => handle_bridge(ws, conn_id, state).await,
        None => Ok(()),
    }
}

async fn handle_hub(ws: WsStream, node_id: String, state: Arc<RelayState>) -> Result<(), String> {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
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

    loop {
        tokio::select! {
            maybe_notice = rx.recv() => {
                let Some(text) = maybe_notice else { break; };
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            _ = ticker.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {}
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
    let (tx, rx) = oneshot::channel::<WsStream>();
    {
        let mut pending = state.pending.lock().await;
        pending.insert(conn_id.clone(), tx);
    }

    let notice = serde_json::to_string(&AcceptNotice {
        kind: "accept",
        conn_id: conn_id.clone(),
    })
    .map_err(|e| format!("序列化通知失败: {e}"))?;

    if hub_tx.send(notice).is_err() {
        state.pending.lock().await.remove(&conn_id);
        let _ = link_ws.close(None).await;
        return Err(format!("Hub 控制通道已关闭: {node_id}"));
    }

    let hub_ws = match tokio::time::timeout(BRIDGE_TIMEOUT, rx).await {
        Ok(Ok(ws)) => ws,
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
) -> Result<(), String> {
    let waiter = state.pending.lock().await.remove(&conn_id);
    match waiter {
        Some(tx) => {
            if tx.send(ws).is_err() {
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

    let a_to_b = async {
        while let Some(Ok(msg)) = a_rx.next().await {
            if forward_msg(&mut b_tx, msg).await.is_err() {
                break;
            }
        }
        let _ = b_tx.close().await;
    };

    let b_to_a = async {
        while let Some(Ok(msg)) = b_rx.next().await {
            if forward_msg(&mut a_tx, msg).await.is_err() {
                break;
            }
        }
        let _ = a_tx.close().await;
    };

    tokio::select! {
        _ = a_to_b => {}
        _ = b_to_a => {}
    }
}

async fn forward_msg<S, E>(sink: &mut S, msg: Message) -> Result<(), ()>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    match msg {
        Message::Binary(_) | Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {
            sink.send(msg).await.map_err(|_| ())
        }
        Message::Close(_) => Err(()),
        Message::Frame(_) => Ok(()),
    }
}

fn check_token(expected: Option<&str>, actual: Option<&String>) -> Result<(), ErrorResponse> {
    if let Some(secret) = expected
        && actual.map(String::as_str) != Some(secret)
    {
        return Err(http_reply(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    Ok(())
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
}
