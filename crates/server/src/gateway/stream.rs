//! 单条连接的握手、心跳、并发指令分发、实时踢下线与按序号补齐的事件推送。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorCode, ErrorPayload, Event, EventEnvelope, LinkLevel, PROTOCOL_VERSION,
    RpcResult, ServerFrame, ServerInfo,
};
use mesh_transport::Channel;
use serde::Deserialize;
use tokio::sync::{Semaphore, broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::router;

/// 每次断线重连默认最大一次性补齐事件条数。
pub const DEFAULT_CATCHUP_LIMIT: u32 = 2000;
/// 交错补齐单轮批大小，确保大积压重连期间不阻塞首屏 RPC 与心跳。
const CATCHUP_CHUNK_LIMIT: u32 = 200;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// 未认证连接最长存活时长与单帧大小上限（仅用于单次兑换配对码）。
const UNAUTH_CONN_TTL: Duration = Duration::from_secs(15);
const UNAUTH_MAX_FRAME_BYTES: usize = 16 * 1024;
const UNKNOWN_REQ_ID_MAX_BYTES: usize = 64 * 1024;
/// 已认证连接读空闲超时（远大于 20s/30s 心跳周期，清理僵尸半开连接）。
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 单条连接允许同时在途的 RPC 请求上限，防止慢请求阻塞心跳/推流或打爆任务池。
const MAX_INFLIGHT_RPCS: usize = 32;

/// 处理一条传输通道的完整生命周期。
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    let channel: Arc<dyn Channel> = Arc::from(channel);
    let peer = channel.peer_label();
    let hello = match read_hello(channel.as_ref()).await {
        Ok(hello) => hello,
        Err(error) => {
            reject(channel.as_ref(), error).await;
            return;
        }
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let detail = format!("Hub {PROTOCOL_VERSION}，Link {}", hello.protocol_version);
        reject(
            channel.as_ref(),
            ErrorPayload::new(ErrorCode::ProtocolMismatch, detail),
        )
        .await;
        return;
    }

    // 先订阅撤销广播再做鉴权，消除建连握手期间的 TOCTOU 逃逸窗口。
    let mut revocations = Some(state.auth.subscribe_revocations());
    let mut _unauth_permit = None;
    let principal = if let Some(token) = hello.token.as_deref() {
        match state.auth.authenticate(&peer, token).await {
            Ok(principal) => Some(principal),
            Err(err) => {
                reject(channel.as_ref(), err.into()).await;
                return;
            }
        }
    } else {
        let Ok(permit) = Arc::clone(&state.unauth_conns).try_acquire_owned() else {
            reject(
                channel.as_ref(),
                ErrorPayload::new(ErrorCode::Transport, "未认证配对连接数已达上限，请稍后重试"),
            )
            .await;
            return;
        };
        _unauth_permit = Some(permit);
        revocations = None;
        None
    };

    let mut events = principal.as_ref().map(|_| state.sessions.subscribe());
    let mut ephemeral = principal.as_ref().map(|_| state.ephemeral_tx.subscribe());
    let (server_info, latest_seq, link) = if let Some(ref auth_principal) = principal {
        let seq = match state.store.latest_seq().await {
            Ok(seq) => seq,
            Err(err) => {
                reject(channel.as_ref(), err.into()).await;
                return;
            }
        };
        let link = state.auth.link(&auth_principal.link_id).await.ok();
        (state.server_info().await, seq, link)
    } else {
        // 未认证连接最小化暴露，不泄漏 node_id、主机名、本机路径与真实事件活动序号。
        (
            ServerInfo {
                node_id: String::new(),
                name: String::new(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                platform: String::new(),
                data_dir: String::new(),
                log_path: String::new(),
            },
            0,
            None,
        )
    };
    if !send_frame(
        channel.as_ref(),
        &ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: server_info,
            latest_seq,
            link,
        },
    )
    .await
    {
        let _ = channel.close().await;
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut shutdown_rx = state.shutdown_rx.clone();
    let (last_sent, catchup_until) = match (principal.is_some(), hello.since_seq) {
        (true, Some(since)) if since < latest_seq => (since, Some(latest_seq)),
        _ => (latest_seq, None),
    };
    run_loop(
        &channel,
        &peer,
        &state,
        principal,
        &mut events,
        &mut ephemeral,
        &mut revocations,
        &mut shutdown_rx,
        &cancel_tx,
        &cancel_rx,
        last_sent,
        catchup_until,
    )
    .await;
    let _ = cancel_tx.send(true);
    let _ = channel.close().await;
}

struct HelloParts {
    protocol_version: u16,
    token: Option<String>,
    since_seq: Option<u64>,
}

async fn read_hello(channel: &dyn Channel) -> Result<HelloParts, ErrorPayload> {
    let bytes = match tokio::time::timeout(HELLO_TIMEOUT, channel.recv()).await {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) | Ok(Err(_)) => return Err(ErrorCode::Disconnected.into()),
        Err(_) => return Err(ErrorCode::Timeout.into()),
    };
    if bytes.len() > UNAUTH_MAX_FRAME_BYTES {
        return Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "Hello 帧超出大小上限",
        ));
    }
    match serde_json::from_slice::<ClientFrame>(&bytes) {
        Ok(ClientFrame::Hello {
            protocol_version,
            token,
            since_seq,
        }) => Ok(HelloParts {
            protocol_version,
            token: token.filter(|value| !value.is_empty()),
            since_seq,
        }),
        Ok(_) => Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            "首帧不是 Hello",
        )),
        Err(err) => Err(ErrorPayload::new(
            ErrorCode::ProtocolMismatch,
            err.to_string(),
        )),
    }
}

/// 告知对端拒绝原因并关闭连接。
async fn reject(channel: &dyn Channel, error: ErrorPayload) {
    let _ = send_frame(channel, &ServerFrame::Rejected { error }).await;
    let _ = channel.close().await;
}

/// 单批次交错补齐（每批最多 `CATCHUP_CHUNK_LIMIT` 条），避免阻塞首屏 RPC、心跳与即时踢下线。
async fn catch_up_step(
    channel: &dyn Channel,
    state: &AppState,
    cursor: u64,
    link_id: &str,
    revocations: &mut Option<broadcast::Receiver<String>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> (u64, bool, bool) {
    if *shutdown_rx.borrow() || poll_revoked_now(state, link_id, revocations).await {
        return (cursor, false, true);
    }
    let batch = match state
        .store
        .list_events_since(cursor, CATCHUP_CHUNK_LIMIT)
        .await
    {
        Ok(batch) => batch,
        Err(err) => {
            // 补齐失败禁止静默跳过并推进实时游标，直接断连让客户端持原游标重试。
            tracing::warn!("补齐事件失败，断开连接以待客户端续传: {err}");
            return (cursor, false, true);
        }
    };
    if batch.is_empty() {
        return (cursor, true, true);
    }
    let mut next_cursor = cursor;
    for envelope in &batch {
        let frame = ServerFrame::Event {
            envelope: envelope.clone(),
        };
        let sent = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => false,
            _ = wait_self_revoked(state, link_id, revocations) => {
                let error = ErrorCode::Unauthorized.into();
                let _ = send_frame(channel, &ServerFrame::Rejected { error }).await;
                return (next_cursor, false, true);
            }
            ok = send_frame(channel, &frame) => ok,
        };
        if !sent {
            return (next_cursor, false, true);
        }
        next_cursor = envelope.seq;
    }
    let done = (batch.len() as u32) < CATCHUP_CHUNK_LIMIT;
    (next_cursor, true, done)
}

async fn poll_revoked_now(
    state: &AppState,
    link_id: &str,
    revocations: &mut Option<broadcast::Receiver<String>>,
) -> bool {
    let Some(rx) = revocations.as_mut() else {
        return false;
    };
    loop {
        match rx.try_recv() {
            Ok(id) if id == link_id => return true,
            Ok(_) => continue,
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                return state.auth.link(link_id).await.is_err();
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                *revocations = None;
                return false;
            }
            Err(broadcast::error::TryRecvError::Empty) => return false,
        }
    }
}

/// 仅当本连接的 `link_id` 真正被撤销时返回，避免其他 Link 的撤销广播中断本连接正在发送的帧。
async fn wait_self_revoked(
    state: &AppState,
    link_id: &str,
    revocations: &mut Option<broadcast::Receiver<String>>,
) {
    let Some(rx) = revocations.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        match rx.recv().await {
            Ok(id) if id == link_id => return,
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if state.auth.link(link_id).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => {
                *revocations = None;
                std::future::pending::<()>().await;
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    channel: &Arc<dyn Channel>,
    peer: &str,
    state: &Arc<AppState>,
    principal: Option<Principal>,
    events: &mut Option<broadcast::Receiver<EventEnvelope>>,
    ephemeral: &mut Option<broadcast::Receiver<EventEnvelope>>,
    revocations: &mut Option<broadcast::Receiver<String>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    cancel_tx: &watch::Sender<bool>,
    cancel_rx: &watch::Receiver<bool>,
    mut last_sent: u64,
    mut catchup_until: Option<u64>,
) {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS));
    let link_id = principal.as_ref().map(|p| p.link_id.clone());
    let unauth_deadline = principal
        .is_none()
        .then(|| tokio::time::Instant::now() + UNAUTH_CONN_TTL);
    // 显式读空闲截止时刻：仅收到对端入站帧时顺延，防止高频出站事件掩盖半开僵尸连接。
    let mut idle_deadline = tokio::time::Instant::now() + CONN_IDLE_TIMEOUT;
    let mut unauth_attempts: u8 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let catching_up = catchup_until.is_some_and(|target| last_sent < target);
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            revoked = next_broadcast(revocations) => {
                if handle_revocation(
                    channel.as_ref(),
                    state,
                    link_id.as_deref(),
                    revoked,
                    revocations,
                )
                .await
                {
                    let _ = cancel_tx.send(true);
                    break;
                }
            }
            _ = wait_unauth_deadline(unauth_deadline) => {
                let _ = send_frame(
                    channel.as_ref(),
                    &ServerFrame::Rejected { error: ErrorCode::Timeout.into() },
                )
                .await;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                tracing::debug!(peer, "连接读空闲超时，断开连接");
                break;
            }
            incoming = channel.recv() => {
                let bytes = match incoming {
                    Ok(Some(bytes)) => {
                        idle_deadline = tokio::time::Instant::now() + CONN_IDLE_TIMEOUT;
                        bytes
                    }
                    Ok(None) | Err(_) => break,
                };
                if principal.is_none() && bytes.len() > UNAUTH_MAX_FRAME_BYTES {
                    tracing::warn!("未认证连接发送超大帧，已断开");
                    break;
                }
                let frame = match serde_json::from_slice::<ClientFrame>(&bytes) {
                    Ok(frame) => frame,
                    Err(err) => {
                        if let Some(id) = request_id(&bytes) {
                            tracing::warn!("不支持的指令: {err}");
                            let result = RpcResult::Err(ErrorPayload::new(
                                ErrorCode::Unsupported,
                                err.to_string(),
                            ));
                            if send_frame(channel.as_ref(), &ServerFrame::Response { id, result }).await {
                                continue;
                            }
                        } else {
                            tracing::warn!("无法解析的帧，断开连接: {err}");
                        }
                        break;
                    }
                };
                if principal.is_none() && matches!(frame, ClientFrame::Request { .. }) {
                    unauth_attempts = unauth_attempts.saturating_add(1);
                    if unauth_attempts > 1 {
                        let _ = send_frame(
                            channel.as_ref(),
                            &ServerFrame::Rejected { error: ErrorCode::Unauthorized.into() },
                        )
                        .await;
                        break;
                    }
                }
                if !handle_client(channel, peer, state, principal.as_ref(), &inflight, cancel_rx, frame).await {
                    break;
                }
            }
            _ = async {}, if catching_up => {
                let lid = link_id.as_deref().unwrap_or("");
                let (cursor, alive, done) = catch_up_step(
                    channel.as_ref(),
                    state,
                    last_sent,
                    lid,
                    revocations,
                    shutdown_rx,
                )
                .await;
                if !alive {
                    break;
                }
                last_sent = cursor;
                if done || catchup_until.is_some_and(|target| last_sent >= target) {
                    catchup_until = None;
                }
            }
            event = next_broadcast(events), if !catching_up => {
                match event {
                    Some(Ok(envelope)) if envelope.seq > last_sent => {
                        if !send_frame(channel.as_ref(), &ServerFrame::Event { envelope: envelope.clone() }).await {
                            break;
                        }
                        last_sent = envelope.seq;
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        tracing::debug!(skipped, "客户端事件通道滞后，转为数据库交错补齐");
                        match state.store.latest_seq().await {
                            Ok(latest) => catchup_until = Some(latest),
                            Err(err) => {
                                tracing::warn!("滞后补齐查最新序号失败，断连重试: {err}");
                                break;
                            }
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        *events = None;
                    }
                    Some(Ok(_)) | None => {}
                }
            }
            live_frame = next_broadcast(ephemeral), if !catching_up => {
                match live_frame {
                    Some(Ok(envelope)) => {
                        let admin_only = matches!(
                            envelope.event,
                            Event::TerminalOutput { .. }
                                | Event::TerminalExited { .. }
                                | Event::WebScreencastFrame { .. }
                                | Event::WebTargetsChanged { .. }
                        );
                        if admin_only
                            && !principal
                                .as_ref()
                                .is_some_and(|p| p.level == LinkLevel::Admin)
                        {
                            continue;
                        }
                        if !send_frame(channel.as_ref(), &ServerFrame::Event { envelope }).await {
                            break;
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(_))) => {}
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        *ephemeral = None;
                    }
                    None => {}
                }
            }
        }
    }
}

async fn handle_revocation(
    channel: &dyn Channel,
    state: &AppState,
    link_id: Option<&str>,
    revoked: Option<Result<String, broadcast::error::RecvError>>,
    revocations: &mut Option<broadcast::Receiver<String>>,
) -> bool {
    match revoked {
        Some(Ok(id)) if link_id == Some(id.as_str()) => {
            let error = ErrorCode::Unauthorized.into();
            let _ = send_frame(channel, &ServerFrame::Rejected { error }).await;
            true
        }
        Some(Err(broadcast::error::RecvError::Lagged(_))) => {
            if let Some(id) = link_id
                && state.auth.link(id).await.is_err()
            {
                let error = ErrorCode::Unauthorized.into();
                let _ = send_frame(channel, &ServerFrame::Rejected { error }).await;
                return true;
            }
            false
        }
        Some(Err(broadcast::error::RecvError::Closed)) => {
            *revocations = None;
            false
        }
        _ => false,
    }
}

async fn handle_client(
    channel: &Arc<dyn Channel>,
    peer: &str,
    state: &Arc<AppState>,
    principal: Option<&Principal>,
    inflight: &Arc<Semaphore>,
    cancel_rx: &watch::Receiver<bool>,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => {
            send_frame(channel.as_ref(), &ServerFrame::HeartbeatAck { ts }).await
        }
        ClientFrame::Request { id, command } => {
            let Ok(permit) = Arc::clone(inflight).try_acquire_owned() else {
                let result = RpcResult::Err(ErrorPayload::new(
                    ErrorCode::SessionBusy,
                    "在途并发请求过多，请稍后重试",
                ));
                return send_frame(channel.as_ref(), &ServerFrame::Response { id, result }).await;
            };
            let channel = Arc::clone(channel);
            let peer = peer.to_owned();
            let state = Arc::clone(state);
            let principal = principal.cloned();
            let mut cancel = cancel_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let result = tokio::select! {
                    biased;
                    _ = cancel.changed() => return,
                    res = router::dispatch(&state, principal.as_ref(), &peer, command) => res,
                };
                if *cancel.borrow() {
                    return;
                }
                let _ = send_frame(channel.as_ref(), &ServerFrame::Response { id, result }).await;
            });
            true
        }
        ClientFrame::Hello { .. } => true,
    }
}

#[derive(Deserialize)]
struct RequestHeader<'a> {
    frame: &'a str,
    id: u64,
}

/// 轻量提取未知请求帧的 `id`（不分配 `serde_json::Value` 树，防止大帧二次解析放大）。
fn request_id(bytes: &[u8]) -> Option<u64> {
    if bytes.len() > UNKNOWN_REQ_ID_MAX_BYTES {
        return None;
    }
    let header: RequestHeader<'_> = serde_json::from_slice(bytes).ok()?;
    (header.frame == "request").then_some(header.id)
}

async fn wait_unauth_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn next_broadcast<T: Clone>(
    rx: &mut Option<broadcast::Receiver<T>>,
) -> Option<Result<T, broadcast::error::RecvError>> {
    match rx.as_mut() {
        Some(receiver) => Some(receiver.recv().await),
        None => std::future::pending().await,
    }
}

async fn send_frame(channel: &dyn Channel, frame: &ServerFrame) -> bool {
    match serde_json::to_vec(frame) {
        Ok(bytes) => channel.send(bytes).await.is_ok(),
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::request_id;

    #[test]
    fn extracts_id_only_from_request_frames() {
        let unknown = br#"{"frame":"request","id":7,"command":{"type":"future_command"}}"#;
        assert_eq!(request_id(unknown), Some(7));
        assert_eq!(request_id(br#"{"frame":"heartbeat","ts":1}"#), None);
        assert_eq!(request_id(b"not json"), None);
    }
}
