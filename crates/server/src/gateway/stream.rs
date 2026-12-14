//! 单条连接的握手、心跳、并发指令分发、实时踢下线与按序号补齐的事件推送。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, EventEnvelope, PROTOCOL_VERSION, Reply,
    RpcResult, ServerFrame, ServerInfo,
};
use mesh_transport::Channel;
use serde::Deserialize;
use tokio::sync::{Semaphore, broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::router;
use crate::gateway::stream_sync::{
    ChildSessionCache, OutboundWriter, SendState, catch_up_step, control_events, reject,
    visible_latest_seq, wait_revoked,
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// 未认证连接最长存活时长与单帧大小上限（仅用于单次兑换配对码）。
const UNAUTH_CONN_TTL: Duration = Duration::from_secs(15);
const UNAUTH_MAX_FRAME_BYTES: usize = 16 * 1024;
const UNKNOWN_REQ_ID_MAX_BYTES: usize = 64 * 1024;
/// 已认证连接读空闲超时（远大于 20s/30s 心跳周期，清理僵尸半开连接）。
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 单条连接允许同时在途的 RPC 请求上限，防止慢请求阻塞心跳/推流或打爆任务池。
const MAX_INFLIGHT_RPCS: usize = 32;

struct Handshake {
    principal: Option<Principal>,
    unauth_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    revocations: broadcast::Receiver<String>,
    events: Option<broadcast::Receiver<EventEnvelope>>,
    ephemeral: Option<broadcast::Receiver<EventEnvelope>>,
    welcome: ServerFrame,
    sync: SyncCursor,
    child_cache: ChildSessionCache,
}

async fn handshake(
    channel: &dyn Channel,
    peer: &str,
    state: &Arc<AppState>,
) -> Result<Handshake, Option<ErrorPayload>> {
    // 预握手读 Hello 使用独立的短超时大槽位，读完立即归还，避免 16 槽未认证配对池锁死合法设备登录。
    let pre_hello_permit = Arc::clone(&state.pre_hello_conns)
        .try_acquire_owned()
        .map_err(|_| {
            Some(ErrorPayload::new(
                ErrorCode::Transport,
                "握手并发连接已达上限，请稍后重试",
            ))
        })?;
    let hello = read_hello(channel).await.map_err(Some)?;
    drop(pre_hello_permit);
    if hello.protocol_version != PROTOCOL_VERSION {
        let detail = format!("Hub {PROTOCOL_VERSION}，Link {}", hello.protocol_version);
        return Err(Some(ErrorPayload::new(ErrorCode::ProtocolMismatch, detail)));
    }

    // 先订阅撤销广播再做鉴权，消除建连握手期间的 TOCTOU 逃逸窗口。
    let revocations = state.auth.subscribe_revocations();
    let mut unauth_permit = None;
    let principal = if let Some(token) = hello.token.as_deref() {
        let principal = state
            .auth
            .authenticate(peer, token)
            .await
            .map_err(|err| Some(err.into()))?;
        if let Err(err) = channel.unlock_large_frames().await {
            tracing::warn!(%peer, "鉴权后放行大帧限额失败，关闭连接: {err}");
            return Err(None);
        }
        Some(principal)
    } else {
        let permit = Arc::clone(&state.unauth_conns)
            .try_acquire_owned()
            .map_err(|_| {
                Some(ErrorPayload::new(
                    ErrorCode::Transport,
                    "未认证配对连接数已达上限，请稍后重试",
                ))
            })?;
        unauth_permit = Some(permit);
        None
    };

    let events = principal.as_ref().map(|_| state.sessions.subscribe());
    let ephemeral = principal.as_ref().map(|_| state.ephemeral_tx.subscribe());
    let mut child_cache = ChildSessionCache::default();
    let (server, raw_seq, visible_seq, link) = if let Some(auth_principal) = principal.as_ref() {
        let raw_seq = state.store.latest_seq().await.map_err(|e| Some(e.into()))?;
        let visible_seq = visible_latest_seq(state, &mut child_cache, raw_seq)
            .await
            .map_err(|e| Some(e.into()))?;
        let link = state
            .auth
            .link(&auth_principal.link_id)
            .await
            .map_err(|e| Some(e.into()))?;
        (state.server_info().await, raw_seq, visible_seq, Some(link))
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
            0,
            None,
        )
    };
    let sync = match (principal.is_some(), hello.since_seq) {
        (true, Some(since)) if since < visible_seq => SyncCursor {
            last_sent: since,
            catchup_until: Some(visible_seq),
            initial_raw_seq: Some(raw_seq),
        },
        (true, _) => SyncCursor {
            last_sent: raw_seq,
            catchup_until: None,
            initial_raw_seq: None,
        },
        (false, _) => SyncCursor::default(),
    };
    Ok(Handshake {
        principal,
        unauth_permit,
        revocations,
        events,
        ephemeral,
        welcome: ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server,
            latest_seq: visible_seq,
            link,
        },
        sync,
        child_cache,
    })
}

/// 处理一条传输通道的完整生命周期。
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    let channel: Arc<dyn Channel> = Arc::from(channel);
    let peer = channel.peer_label();
    let hs = match handshake(channel.as_ref(), &peer, &state).await {
        Ok(hs) => hs,
        Err(Some(err)) => {
            reject(channel.as_ref(), err).await;
            return;
        }
        Err(None) => {
            let _ = channel.close().await;
            return;
        }
    };
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    if !writer.send_and_wait(true, hs.welcome).await {
        writer.abort();
        drop(writer);
        let _ = channel.close().await;
        let _ = writer_task.await;
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let conn_id = uuid::Uuid::new_v4();
    let conn = Connection {
        conn_id,
        channel: &channel,
        writer: &writer,
        peer: &peer,
        state: &state,
        principal: hs.principal,
        cancel_rx,
        inflight: Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS)),
    };
    run_loop(
        conn,
        hs.events,
        hs.ephemeral,
        hs.revocations,
        hs.child_cache,
        hs.sync,
    )
    .await;
    drop(hs.unauth_permit);
    let _ = cancel_tx.send(true);
    // 等全部附着请求退出后回收，避免并发提交把已断开连接的流重新插入。
    cancel_tx.closed().await;
    state.web_preview.detach_for_conn(conn_id).await;
    drop(writer);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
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

#[derive(Default)]
struct SyncCursor {
    last_sent: u64,
    catchup_until: Option<u64>,
    initial_raw_seq: Option<u64>,
}

struct Connection<'a> {
    conn_id: uuid::Uuid,
    channel: &'a Arc<dyn Channel>,
    writer: &'a OutboundWriter,
    peer: &'a str,
    state: &'a Arc<AppState>,
    principal: Option<Principal>,
    cancel_rx: watch::Receiver<bool>,
    inflight: Arc<Semaphore>,
}

async fn run_loop(
    conn: Connection<'_>,
    mut events: Option<broadcast::Receiver<EventEnvelope>>,
    mut ephemeral: Option<broadcast::Receiver<EventEnvelope>>,
    revocations: broadcast::Receiver<String>,
    mut child_cache: ChildSessionCache,
    mut sync: SyncCursor,
) {
    let (channel, writer, state, peer, principal) = (
        conn.channel,
        conn.writer,
        conn.state,
        conn.peer,
        &conn.principal,
    );
    let mut shutdown_rx = state.shutdown_rx.clone();
    let frames = state.web_preview.web_frames(conn.conn_id).await;
    // 补齐和实时阶段轮询同一个撤销监听器，避免切换阶段丢失滞后后的重新核验。
    let revoked = wait_revoked(&state.auth, principal.as_ref(), revocations);
    tokio::pin!(revoked);
    let unauth_deadline = principal
        .is_none()
        .then(|| tokio::time::Instant::now() + UNAUTH_CONN_TTL);
    // 显式读空闲截止时刻：仅收到对端入站帧时顺延，防止高频出站事件掩盖半开僵尸连接。
    let mut idle_deadline = tokio::time::Instant::now() + CONN_IDLE_TIMEOUT;
    let mut unauth_frames: u8 = 0;
    let mut unauth_requests: u8 = 0;
    let mut controls = Vec::new();

    loop {
        if *shutdown_rx.borrow() {
            writer.abort();
            break;
        }
        let can_send_data = writer.has_data_capacity();
        let catching_up = sync
            .catchup_until
            .is_some_and(|target| sync.last_sent < target);
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                writer.abort();
                break;
            }
            _ = &mut revoked => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => writer.abort(),
                    _ = writer.reject_and_close(ErrorCode::Unauthorized.into()) => {}
                }
                break;
            }
            _ = writer.closed() => break,
            _ = wait_unauth_deadline(unauth_deadline) => {
                writer.reject_and_close(ErrorCode::Timeout.into()).await;
                break;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                tracing::debug!(peer, "连接读空闲超时，断开连接");
                writer.abort();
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
                if principal.is_none() {
                    if bytes.len() > UNAUTH_MAX_FRAME_BYTES {
                        tracing::warn!("未认证连接发送超大帧，已断开");
                        break;
                    }
                    // 未认证连接全生命周期至多允许 3 帧（覆盖单次配对请求与建连首探心跳），杜绝刷帧滥用。
                    unauth_frames = unauth_frames.saturating_add(1);
                    if unauth_frames > 3 {
                        writer.reject_and_close(ErrorCode::Unauthorized.into()).await;
                        break;
                    }
                }
                let frame = match serde_json::from_slice::<ClientFrame>(&bytes) {
                    Ok(frame) => frame,
                    Err(err) => {
                        if principal.is_some()
                            && let Some(id) = request_id(&bytes)
                        {
                            tracing::warn!("不支持的指令: {err}");
                            let result = RpcResult::Err(ErrorPayload::new(
                                ErrorCode::Unsupported,
                                err.to_string(),
                            ));
                            if !matches!(
                                writer.try_send_data(ServerFrame::Response { id, result }),
                                SendState::Closed
                            ) {
                                continue;
                            }
                        } else {
                            tracing::warn!("无法解析的帧，断开连接: {err}");
                        }
                        break;
                    }
                };
                if principal.is_none() {
                    match frame {
                        ClientFrame::Request { .. } => {
                            unauth_requests = unauth_requests.saturating_add(1);
                            if unauth_requests > 1 {
                                writer.reject_and_close(ErrorCode::Unauthorized.into()).await;
                                break;
                            }
                        }
                        ClientFrame::Hello { .. } => break,
                        ClientFrame::Heartbeat { .. } => {}
                    }
                }
                if !handle_client(&conn, frame) {
                    break;
                }
            }
            alive = writer.wait_data_capacity(), if !can_send_data => {
                if !alive {
                    break;
                }
            }
            _ = async {}, if can_send_data && !controls.is_empty() => {
                if let Some(event) = controls.last()
                    && frames.forward_control(event, |envelope| matches!(
                        writer.try_send_data(ServerFrame::Event { envelope }), SendState::Sent
                    )) {
                    controls.pop();
                }
            }
            control = next_broadcast(&mut ephemeral), if can_send_data && controls.is_empty() => {
                match control {
                    Err(broadcast::error::RecvError::Closed) => ephemeral = None,
                    event => controls = control_events(&frames, event),
                }
            }
            (cursor, alive, done) = catch_up_step(writer, state, &mut child_cache, sync.last_sent),
                if catching_up && can_send_data => {
                if !alive {
                    break;
                }
                sync.last_sent = cursor;
                if done || sync.catchup_until.is_some_and(|target| sync.last_sent >= target) {
                    if let Some(raw) = sync.initial_raw_seq.take() {
                        sync.last_sent = sync.last_sent.max(raw);
                    }
                    sync.catchup_until = None;
                }
            }
            event = next_broadcast(&mut events), if !catching_up && can_send_data => {
                match event {
                    Ok(envelope) if envelope.seq > sync.last_sent => {
                        let seq = envelope.seq;
                        if child_cache.should_skip_for_link(state, &envelope).await {
                            sync.last_sent = seq;
                            continue;
                        }
                        match writer.try_send_data(ServerFrame::Event { envelope }) {
                            SendState::Sent => sync.last_sent = seq,
                            SendState::Full => sync.catchup_until = Some(seq),
                            SendState::Closed => break,
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "客户端事件通道滞后，转为数据库交错补齐");
                        match state.store.latest_seq().await {
                            Ok(latest) => sync.catchup_until = Some(latest),
                            Err(err) => {
                                tracing::warn!("滞后补齐查最新序号失败，断连重试: {err}");
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => events = None,
                    Ok(_) => {}
                }
            }
            envelope = frames.recv(), if !catching_up && principal.is_some() && can_send_data => {
                if matches!(
                    writer.try_send_data(ServerFrame::Event { envelope }),
                    SendState::Closed
                ) {
                    break;
                }
            }
        }
    }
}

fn handle_client(conn: &Connection<'_>, frame: ClientFrame) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => conn
            .writer
            .try_send_control(ServerFrame::HeartbeatAck { ts }),
        ClientFrame::Request { id, command } => {
            let Ok(permit) = Arc::clone(&conn.inflight).try_acquire_owned() else {
                let result = RpcResult::Err(ErrorPayload::new(
                    ErrorCode::SessionBusy,
                    "在途并发请求过多，请稍后重试",
                ));
                return !matches!(
                    conn.writer
                        .try_send_data(ServerFrame::Response { id, result }),
                    SendState::Closed
                );
            };
            let writer = conn.writer.clone();
            let conn_id = conn.conn_id;
            let peer = conn.peer.to_owned();
            let state = Arc::clone(conn.state);
            let principal = conn.principal.clone();
            let mut cancel = conn.cancel_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let stop = matches!(command, Command::StopHub);
                let result = tokio::select! {
                    biased;
                    _ = cancel.changed() => return,
                    result = router::dispatch(&state, conn_id, principal.as_ref(), &peer, command) => result,
                };
                let stop = stop && matches!(&result, RpcResult::Ok(reply) if **reply == Reply::Ok);
                let frame = ServerFrame::Response { id, result };
                let sent = if stop {
                    state
                        .stop_after_reply(writer.send_and_wait(false, frame))
                        .await
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return,
                        sent = writer.send_data(frame) => sent,
                    }
                };
                if !sent {
                    tracing::warn!(id, "发送请求响应失败，关闭连接");
                    writer.abort();
                }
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
) -> Result<T, broadcast::error::RecvError> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_connection, request_id};
    use crate::gateway::tests::{TestChannel, encode_hello, next_frame, pair_link, test_app_state};
    use mesh_protocol::{ErrorCode, Event, HubScope, ServerFrame};
    use std::sync::Arc;

    #[test]
    fn extracts_id_only_from_request_frames() {
        let unknown = br#"{"frame":"request","id":7,"command":{"type":"future_command"}}"#;
        assert_eq!(request_id(unknown), Some(7));
        assert_eq!(request_id(br#"{"frame":"heartbeat","ts":1}"#), None);
        assert_eq!(request_id(b"not json"), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn link_revoked_between_authenticate_and_welcome_is_rejected_without_welcome() {
        let (_dir, state) = test_app_state().await.unwrap();
        let (admin, _) = pair_link(&state, "主端").await;
        let (victim, token) = pair_link(&state, "待撤销端").await;
        let ev = Event::HubInvalidated {
            scope: HubScope::Links,
        };
        state.store.append_event(None, ev).await.unwrap();
        let (auth, aid, vid) = (Arc::clone(&state.auth), admin.id, victim.id);
        let rt = tokio::runtime::Handle::current();
        let hook = Box::new(move || {
            let _ = std::thread::spawn(move || {
                let _ = rt.block_on(auth.revoke_link(&aid, &vid));
            })
            .join();
        });
        let (ch, in_tx, mut out_rx) = TestChannel::pair(None, Some(hook));
        let _ = in_tx.send(encode_hello(Some(token), None));
        drop(in_tx);
        handle_connection(ch, Arc::clone(&state)).await;
        let first = next_frame(&mut out_rx).await;
        assert!(
            matches!(first, ServerFrame::Rejected { error } if error.code == ErrorCode::Unauthorized)
        );
        assert!(out_rx.try_recv().is_err());
    }
}
