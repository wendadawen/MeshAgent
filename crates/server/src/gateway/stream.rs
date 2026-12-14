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
    ChildSessionCache, catch_up_step, forward_ephemeral, reject, send_frame, wait_revoked,
};

/// 每次断线重连默认最大一次性补齐事件条数。
pub const DEFAULT_CATCHUP_LIMIT: u32 = 2000;

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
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
    // 预握手读 Hello 使用独立的短超时大槽位，读完立即归还，避免 16 槽未认证配对池锁死合法设备登录。
    let pre_hello_permit = match Arc::clone(&state.pre_hello_conns).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let err = ErrorPayload::new(ErrorCode::Transport, "握手并发连接已达上限，请稍后重试");
            reject(channel.as_ref(), err).await;
            return;
        }
    };
    let hello = match read_hello(channel.as_ref()).await {
        Ok(hello) => hello,
        Err(error) => {
            reject(channel.as_ref(), error).await;
            return;
        }
    };
    drop(pre_hello_permit);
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
    let revocations = state.auth.subscribe_revocations();
    let mut unauth_permit = None;
    let principal = if let Some(token) = hello.token.as_deref() {
        match state.auth.authenticate(&peer, token).await {
            Ok(principal) => {
                if let Err(err) = channel.unlock_large_frames().await {
                    tracing::warn!(%peer, "鉴权后放行大帧限额失败，关闭连接: {err}");
                    let _ = channel.close().await;
                    return;
                }
                Some(principal)
            }
            Err(err) => {
                reject(channel.as_ref(), err.into()).await;
                return;
            }
        }
    } else {
        let Ok(permit) = Arc::clone(&state.unauth_conns).try_acquire_owned() else {
            let err =
                ErrorPayload::new(ErrorCode::Transport, "未认证配对连接数已达上限，请稍后重试");
            reject(channel.as_ref(), err).await;
            return;
        };
        unauth_permit = Some(permit);
        None
    };

    let events = principal.as_ref().map(|_| state.sessions.subscribe());
    let ephemeral = principal.as_ref().map(|_| state.ephemeral_tx.subscribe());
    let (server_info, latest_seq, link) = if let Some(auth_principal) = principal.as_ref() {
        let seq = match state.store.latest_seq().await {
            Ok(seq) => seq,
            Err(err) => {
                reject(channel.as_ref(), err.into()).await;
                return;
            }
        };
        let link = match state.auth.link(&auth_principal.link_id).await {
            Ok(info) => Some(info),
            Err(err) => {
                reject(channel.as_ref(), err.into()).await;
                return;
            }
        };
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
    let welcome = ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: server_info,
        latest_seq,
        link,
    };
    if !send_frame(channel.as_ref(), welcome).await {
        let _ = channel.close().await;
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (last_sent, catchup_until) = match (principal.is_some(), hello.since_seq) {
        (true, Some(since)) if since < latest_seq => (since, Some(latest_seq)),
        _ => (latest_seq, None),
    };
    let conn_id = uuid::Uuid::new_v4();
    let conn = Connection {
        conn_id,
        channel: &channel,
        peer: &peer,
        state: &state,
        principal,
        cancel_rx,
        inflight: Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS)),
    };
    run_loop(
        conn,
        events,
        ephemeral,
        revocations,
        last_sent,
        catchup_until,
    )
    .await;
    drop(unauth_permit);
    let _ = cancel_tx.send(true);
    // 等全部附着请求退出后回收，避免并发提交把已断开连接的流重新插入。
    cancel_tx.closed().await;
    state.web_preview.detach_for_conn(conn_id).await;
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

struct Connection<'a> {
    conn_id: uuid::Uuid,
    channel: &'a Arc<dyn Channel>,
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
    mut last_sent: u64,
    mut catchup_until: Option<u64>,
) {
    let (channel, state, peer, principal) = (conn.channel, conn.state, conn.peer, &conn.principal);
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
    let mut child_cache = ChildSessionCache::default();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let catching_up = catchup_until.is_some_and(|target| last_sent < target);
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            _ = &mut revoked => {
                reject(channel.as_ref(), ErrorCode::Unauthorized.into()).await;
                break;
            }
            _ = wait_unauth_deadline(unauth_deadline) => {
                let _ = send_frame(
                    channel.as_ref(),
                    ServerFrame::Rejected { error: ErrorCode::Timeout.into() },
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
                if principal.is_none() {
                    if bytes.len() > UNAUTH_MAX_FRAME_BYTES {
                        tracing::warn!("未认证连接发送超大帧，已断开");
                        break;
                    }
                    // 未认证连接全生命周期至多允许 3 帧（覆盖单次配对请求与建连首探心跳），杜绝刷帧滥用。
                    unauth_frames = unauth_frames.saturating_add(1);
                    if unauth_frames > 3 {
                        reject(channel.as_ref(), ErrorCode::Unauthorized.into()).await;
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
                            if send_frame(channel.as_ref(), ServerFrame::Response { id, result }).await {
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
                                reject(channel.as_ref(), ErrorCode::Unauthorized.into()).await;
                                break;
                            }
                        }
                        ClientFrame::Hello { .. } => break,
                        ClientFrame::Heartbeat { .. } => {}
                    }
                }
                if !handle_client(&conn, frame).await {
                    break;
                }
            }
            control = next_broadcast(&mut ephemeral) => {
                match control {
                    Err(broadcast::error::RecvError::Closed) => ephemeral = None,
                    event => if !forward_ephemeral(channel.as_ref(), &frames, event).await { break; },
                }
            }
            _ = async {}, if catching_up => {
                let (cursor, alive, done) = catch_up_step(
                    channel.as_ref(),
                    state,
                    &mut child_cache,
                    last_sent,
                    revoked.as_mut(),
                    &mut shutdown_rx,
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
            event = next_broadcast(&mut events), if !catching_up => {
                match event {
                    Ok(envelope) if envelope.seq > last_sent => {
                        let seq = envelope.seq;
                        if !child_cache.should_skip_for_link(state, &envelope).await
                            && !send_frame(channel.as_ref(), ServerFrame::Event { envelope }).await
                        {
                            break;
                        }
                        last_sent = seq;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "客户端事件通道滞后，转为数据库交错补齐");
                        match state.store.latest_seq().await {
                            Ok(latest) => catchup_until = Some(latest),
                            Err(err) => {
                                tracing::warn!("滞后补齐查最新序号失败，断连重试: {err}");
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        events = None;
                    }
                    Ok(_) => {}
                }
            }
            envelope = frames.recv(), if !catching_up && principal.is_some() => {
                if !send_frame(channel.as_ref(), ServerFrame::Event { envelope }).await { break; }
            }
        }
    }
}

async fn handle_client(conn: &Connection<'_>, frame: ClientFrame) -> bool {
    let channel = conn.channel;
    match frame {
        ClientFrame::Heartbeat { ts } => {
            send_frame(channel.as_ref(), ServerFrame::HeartbeatAck { ts }).await
        }
        ClientFrame::Request { id, command } => {
            let Ok(permit) = Arc::clone(&conn.inflight).try_acquire_owned() else {
                let result = RpcResult::Err(ErrorPayload::new(
                    ErrorCode::SessionBusy,
                    "在途并发请求过多，请稍后重试",
                ));
                return send_frame(channel.as_ref(), ServerFrame::Response { id, result }).await;
            };
            let channel = Arc::clone(channel);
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
                let send = send_frame(channel.as_ref(), ServerFrame::Response { id, result });
                let sent = if stop {
                    state.stop_after_reply(send).await
                } else {
                    tokio::select! { biased; _ = cancel.changed() => return, sent = send => sent }
                };
                if !sent {
                    tracing::warn!(id, "发送请求响应失败，关闭连接");
                    let _ = channel.close().await;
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
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex};

    use async_trait::async_trait;
    use mesh_protocol::{ClientFrame, ErrorCode, Event, PROTOCOL_VERSION, ServerFrame};
    use mesh_transport::{Channel, TransportError};

    use super::{handle_connection, request_id};

    #[test]
    fn extracts_id_only_from_request_frames() {
        let unknown = br#"{"frame":"request","id":7,"command":{"type":"future_command"}}"#;
        assert_eq!(request_id(unknown), Some(7));
        assert_eq!(request_id(br#"{"frame":"heartbeat","ts":1}"#), None);
        assert_eq!(request_id(b"not json"), None);
    }

    struct MockChannel {
        incoming: StdMutex<VecDeque<Vec<u8>>>,
        sent: Arc<StdMutex<Vec<ServerFrame>>>,
        on_unlock: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[async_trait]
    impl Channel for MockChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            let frame: ServerFrame = serde_json::from_slice(&payload)
                .map_err(|e| TransportError::Codec(e.to_string()))?;
            if let Ok(mut guard) = self.sent.lock() {
                guard.push(frame);
            }
            Ok(())
        }

        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(self.incoming.lock().ok().and_then(|mut q| q.pop_front()))
        }

        async fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }

        fn peer_label(&self) -> String {
            "127.0.0.1:41001".into()
        }

        async fn unlock_large_frames(&self) -> Result<(), TransportError> {
            if let Some(hook) = self.on_unlock.lock().ok().and_then(|mut g| g.take()) {
                hook();
            }
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn link_revoked_between_authenticate_and_welcome_is_rejected_without_welcome()
    -> Result<(), String> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let addrs = vec!["127.0.0.1:1".to_owned()];
        let (c1, _) = state
            .auth
            .create_pairing_code("TestHub", &addrs, None)
            .await
            .map_err(|e| e.to_string())?;
        let (admin, _) = state
            .auth
            .redeem_pairing_code("127.0.0.1:41000", &c1, "主端")
            .await
            .map_err(|e| e.to_string())?;
        let (c2, _) = state
            .auth
            .create_pairing_code("TestHub", &addrs, None)
            .await
            .map_err(|e| e.to_string())?;
        let (victim, victim_token) = state
            .auth
            .redeem_pairing_code("127.0.0.1:41001", &c2, "待撤销端")
            .await
            .map_err(|e| e.to_string())?;
        state
            .store
            .append_event(
                None,
                Event::HubInvalidated {
                    scope: mesh_protocol::HubScope::Links,
                },
            )
            .await
            .map_err(|e| e.to_string())?;

        let hello = serde_json::to_vec(&ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(victim_token),
            since_seq: None,
        })
        .map_err(|e| e.to_string())?;
        let sent = Arc::new(StdMutex::new(Vec::new()));
        let auth_for_hook = Arc::clone(&state.auth);
        let admin_id = admin.id.clone();
        let victim_id = victim.id.clone();
        let rt = tokio::runtime::Handle::current();
        let channel = MockChannel {
            incoming: StdMutex::new(VecDeque::from([hello])),
            sent: Arc::clone(&sent),
            on_unlock: StdMutex::new(Some(Box::new(move || {
                let _ = std::thread::spawn(move || {
                    let _ = rt.block_on(auth_for_hook.revoke_link(&admin_id, &victim_id));
                })
                .join();
            }))),
        };

        handle_connection(Box::new(channel), Arc::clone(&state)).await;

        let frames = sent.lock().map_err(|_| "锁已损坏".to_owned())?.clone();
        assert!(
            !frames
                .iter()
                .any(|f| matches!(f, ServerFrame::Welcome { .. })),
            "鉴权后至 Welcome 前被撤销的 Link 不得收到含 ServerInfo 与 latest_seq 的 Welcome 帧: {frames:?}"
        );
        assert!(
            matches!(
                frames.first(),
                Some(ServerFrame::Rejected { error }) if error.code == ErrorCode::Unauthorized
            ),
            "被撤销的 Link 应直接收到 Unauthorized 拒绝帧，实际: {frames:?}"
        );
        Ok(())
    }
}
