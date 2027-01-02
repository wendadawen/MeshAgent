//! 单条连接的主循环：心跳、并发指令分发、实时踢下线与按序号补齐的事件推送（握手见 `stream_handshake.rs`）。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ErrorPayload, EventEnvelope, Reply, RpcResult, ServerFrame,
    StreamFilter,
};
use mesh_transport::Channel;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::focus::LINK_MAX_HEAVY_INFLIGHT_RPCS;
use crate::gateway::router;
use crate::gateway::stream_handshake::{
    REJECT_CLOSE_TIMEOUT, SyncCursor, UnauthGuard, handshake, reject_with_timeout,
    send_welcome_bounded, settle_catchup_step, wait_opt_watch_true,
};
use crate::gateway::stream_sync::{
    CatchupPage, ChildSessionCache, OutboundWriter, SendState, reject, should_skip_for_conn,
    wait_revoked,
};

/// 已认证连接读空闲超时（远大于 20s/30s 心跳周期，清理僵尸半开连接）。
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 单条连接允许同时在途的常规 RPC 请求上限（仅用于未认证连接兜底）。
const MAX_INFLIGHT_RPCS: usize = 64;
/// 紧急控制指令（中断会话、停止 Hub）的独立并发槽位上限，避免被常规慢请求饿死同时防滥用。
pub(super) const MAX_EMERGENCY_INFLIGHT_RPCS: usize = 16;

/// 处理一条传输通道的完整生命周期。
#[cfg(test)]
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    handle_connection_with_cancel(channel, state, None).await;
}

/// 处理一条传输通道的完整生命周期，并支持外部取消信号（如热切/清空 `relay_url` 时等响应写完再断开旧中继通道）。
pub(crate) async fn handle_connection_with_cancel(
    channel: Box<dyn Channel>,
    state: Arc<AppState>,
    extra_cancel: Option<watch::Receiver<bool>>,
) {
    let channel: Arc<dyn Channel> = Arc::from(channel);
    let peer = channel.peer_label();
    let hs = match handshake(channel.as_ref(), &peer, &state, extra_cancel.clone()).await {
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
    let conn_id = uuid::Uuid::new_v4();
    let (inflight, emergency_inflight, heavy_inflight, evict_rx) =
        if let Some(principal) = hs.principal.as_ref() {
            match state.focus.register_conn(conn_id, &principal.link_id) {
                Some(reg) => (
                    reg.inflight,
                    reg.emergency_inflight,
                    reg.heavy_inflight,
                    Some(reg.evict_rx),
                ),
                None => {
                    reject(
                        channel.as_ref(),
                        ErrorPayload::new(ErrorCode::RateLimited, "同一设备并发连接数已达上限"),
                    )
                    .await;
                    return;
                }
            }
        } else {
            (
                Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS)),
                Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS)),
                Arc::new(Semaphore::new(LINK_MAX_HEAVY_INFLIGHT_RPCS)),
                None,
            )
        };
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    if !send_welcome_bounded(
        &writer,
        hs.welcome,
        state.shutdown_rx.clone(),
        extra_cancel.clone(),
        evict_rx.clone(),
    )
    .await
    {
        drop(hs.unauth_permit);
        state.focus.remove(conn_id);
        writer.abort();
        drop(writer);
        let _ = channel.close().await;
        let mut writer_task = writer_task;
        if tokio::time::timeout(REJECT_CLOSE_TIMEOUT, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let conn = Connection {
        conn_id,
        channel: &channel,
        writer: &writer,
        peer: &peer,
        state: &state,
        principal: hs.principal,
        cancel_rx,
        inflight,
    };
    let loop_ctx = LoopContext {
        events: hs.events,
        ephemeral: hs.ephemeral,
        revocations: hs.revocations,
        child_cache: hs.child_cache,
        sync: hs.sync,
        lan_addrs_rev: hs.lan_addrs_rev,
        emergency_inflight,
        heavy_inflight,
        extra_cancel,
        evict_rx,
    };
    let immediate_unregister = run_loop(conn, loop_ctx).await;
    drop(hs.unauth_permit);
    state.focus.remove(conn_id);
    let _ = cancel_tx.send(true);
    // 等全部附着请求退出后回收；普通闪断给予桌面浏览器宽限期以免清空 AI 会话配额。
    cancel_tx.closed().await;
    router::schedule_desktop_browser_unregister(&state, conn_id, immediate_unregister);
    drop(writer);
    let mut writer_task = writer_task;
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    let _ = channel.close().await;
}

pub(super) struct Connection<'a> {
    pub(super) conn_id: uuid::Uuid,
    pub(super) channel: &'a Arc<dyn Channel>,
    pub(super) writer: &'a OutboundWriter,
    pub(super) peer: &'a str,
    pub(super) state: &'a Arc<AppState>,
    pub(super) principal: Option<Principal>,
    pub(super) cancel_rx: watch::Receiver<bool>,
    pub(super) inflight: Arc<Semaphore>,
}

struct LoopContext {
    events: Option<broadcast::Receiver<EventEnvelope>>,
    ephemeral: Option<broadcast::Receiver<EventEnvelope>>,
    revocations: broadcast::Receiver<String>,
    child_cache: ChildSessionCache,
    sync: SyncCursor,
    lan_addrs_rev: u64,
    emergency_inflight: Arc<Semaphore>,
    heavy_inflight: Arc<Semaphore>,
    extra_cancel: Option<watch::Receiver<bool>>,
    evict_rx: Option<watch::Receiver<bool>>,
}

async fn run_loop(conn: Connection<'_>, ctx: LoopContext) -> bool {
    let LoopContext {
        mut events,
        mut ephemeral,
        revocations,
        mut child_cache,
        mut sync,
        mut lan_addrs_rev,
        emergency_inflight,
        heavy_inflight,
        mut extra_cancel,
        mut evict_rx,
    } = ctx;
    let (channel, writer, state) = (conn.channel, conn.writer, conn.state);
    let (peer, principal) = (conn.peer, &conn.principal);
    let mut shutdown_rx = state.shutdown_rx.clone();
    let revoked = wait_revoked(&state.auth, principal.as_ref(), revocations);
    tokio::pin!(revoked);
    let mut unauth = UnauthGuard::new(principal.is_some());
    let started_at = tokio::time::Instant::now();
    let mut idle_deadline = started_at + CONN_IDLE_TIMEOUT;
    let mut prefer_sync = false;
    let mut catchup = CatchupPage::default();
    if sync.force_resync {
        catchup.schedule_resync(sync.catchup_until.unwrap_or(sync.last_sent));
        sync.force_resync = false;
    }

    let mut immediate_unregister = false;
    let end_reason: &'static str = loop {
        let can_send_data = writer.has_data_capacity();
        let catching_up = catchup.has_pending_resync()
            || sync
                .catchup_until
                .is_some_and(|target| sync.last_sent < target);
        let allow_controls = !prefer_sync
            || (!catching_up && events.as_ref().is_none_or(broadcast::Receiver::is_empty));
        tokio::select! {
            biased;
            _ = async { let _ = shutdown_rx.wait_for(|stop| *stop).await; } => {
                immediate_unregister = true;
                writer.abort();
                break "shutdown";
            }
            _ = wait_opt_watch_true(&mut evict_rx) => {
                writer.abort();
                break "evicted";
            }
            _ = wait_opt_watch_true(&mut extra_cancel) => {
                // 停止接收新请求，只等本连接已提交的中继设置响应写完。
                tokio::select! {
                    _ = shutdown_rx.changed() => immediate_unregister=true,
                    _ = &mut revoked => immediate_unregister=true,
                    _ = wait_opt_watch_true(&mut evict_rx) => {}
                    _ = writer.closed() => {}
                    _ = tokio::time::timeout(Duration::from_secs(15),writer.relay_replies.closed()) => {}
                }
                writer.abort();
                break "relay_cancelled";
            }
            _ = &mut revoked => {
                immediate_unregister = true;
                // 先移除焦点再有界等待拒绝帧写出，杜绝写阻塞撤销连接误压制移动端通知。
                state.focus.remove(conn.conn_id);
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => writer.abort(),
                    _ = reject_with_timeout(writer, ErrorCode::Unauthorized.into()) => {}
                }
                break "revoked";
            }
            _ = writer.closed() => break "writer_closed",
            _ = unauth.wait_deadline() => {
                reject_with_timeout(writer, ErrorCode::Timeout.into()).await;
                break "unauth_timeout";
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                writer.abort();
                break "idle_timeout";
            }
            incoming = channel.recv() => {
                let bytes = match incoming {
                    Ok(Some(bytes)) => {
                        idle_deadline = tokio::time::Instant::now() + CONN_IDLE_TIMEOUT;
                        bytes
                    }
                    Ok(None) => break "peer_eof",
                    Err(_) => break "read_error",
                };
                match unauth.decode_frame(&bytes, writer).await {
                    Ok(Some(ClientFrame::Heartbeat { ts })) => {
                        let lan_addrs = if principal.is_some() {
                            state.lan_addrs.take_if_changed(&mut lan_addrs_rev)
                        } else {
                            Vec::new()
                        };
                        if !writer.try_send_heartbeat_ack(ts, lan_addrs) {
                            break "writer_closed";
                        }
                    }
                    Ok(Some(frame)) => {
                        if !handle_client_inner(&conn, &emergency_inflight, &heavy_inflight, sync.last_sent, frame)
                            .await
                        {
                            break "writer_closed";
                        }
                    }
                    Ok(None) => continue,
                    Err(()) => break "decode_error",
                }
            }
            alive = writer.wait_data_capacity(), if !can_send_data => {
                if !alive {
                    break "writer_closed";
                }
            }
            control = next_broadcast(&mut ephemeral), if can_send_data && allow_controls => {
                match control {
                    Ok(envelope) => {
                        if matches!(
                            writer.try_send_data(ServerFrame::Event { envelope }),
                            SendState::Sent
                        ) {
                            prefer_sync = true;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "瞬态控制通道滞后");
                    }
                    Err(broadcast::error::RecvError::Closed) => ephemeral = None,
                }
            }
            (cursor, alive, done) = catchup.step_to(
                writer,
                state,
                &mut child_cache,
                Some(conn.conn_id),
                sync.last_sent,
                sync.catchup_until,
            ),
                if catching_up && can_send_data => {
                prefer_sync = false;
                if !alive {
                    break "catchup_error";
                }
                settle_catchup_step(&mut catchup, &mut sync, cursor, done);
            }
            event = next_broadcast(&mut events), if !catching_up && can_send_data => {
                prefer_sync = false;
                match event {
                    Ok(mut envelope) if envelope.seq > sync.last_sent => {
                        let seq = envelope.seq;
                        let is_child_heavy = match child_cache.should_skip_for_link(state, &envelope).await {
                            Ok(val) => val,
                            Err(err) => {
                                tracing::warn!(
                                    seq,
                                    "校验事件归属失败，转为数据库补齐而不跳过正文: {err}"
                                );
                                sync.catchup_until = Some(seq);
                                continue;
                            }
                        };
                        if should_skip_for_conn(state, Some(conn.conn_id), &envelope, is_child_heavy) {
                            sync.last_sent = seq;
                            continue;
                        }
                        state.focus.apply_suppress_notify(conn.conn_id, &mut envelope);
                        match writer.try_send_data(ServerFrame::Event { envelope }) {
                            SendState::Sent => sync.last_sent = seq,
                            SendState::Full => sync.catchup_until = Some(seq),
                            SendState::Closed => break "writer_closed",
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "客户端事件通道滞后，重置订阅并转为数据库交错补齐");
                        // 先重置广播游标再查 latest_seq，避免补齐结束后再次 Lagged 或拷贝过期事件。
                        events = Some(state.sessions.subscribe());
                        match state.store.latest_seq().await {
                            Ok(latest) => sync.catchup_until = Some(latest),
                            Err(err) => {
                                tracing::warn!("滞后补齐查最新序号失败，断连重试: {err}");
                                break "lagged_store_error";
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => events = None,
                    Ok(_) => {}
                }
            }
        }
    };
    if principal.is_some()
        && matches!(
            end_reason,
            "idle_timeout" | "read_error" | "writer_closed" | "catchup_error"
        )
    {
        tracing::info!(
            peer,
            reason = end_reason,
            uptime_s = started_at.elapsed().as_secs(),
            "客户端连接异常断开"
        );
    }
    immediate_unregister
}

fn apply_focus(
    conn: &Connection<'_>,
    principal: &Principal,
    session_id: Option<String>,
    active: bool,
    desktop: bool,
    stream: StreamFilter,
    sent_seq: u64,
) -> RpcResult {
    crate::gateway::stream_handshake::validate_focus_args(session_id.as_deref(), &stream)
        .map_or_else(router::fail, |()| {
            if conn.state.focus.set_for_link(
                conn.conn_id,
                &principal.link_id,
                session_id,
                active,
                desktop,
                stream,
            ) {
                router::ok(Reply::Focused { seq: sent_seq })
            } else {
                router::fail(ErrorPayload::new(
                    ErrorCode::Disconnected,
                    "当前连接已被同设备的新连接取代",
                ))
            }
        })
}

#[cfg(test)]
async fn handle_client(conn: &Connection<'_>, frame: ClientFrame) -> bool {
    let emergency_inflight = Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS));
    handle_client_with_emergency(conn, &emergency_inflight, frame).await
}

#[cfg(test)]
pub(super) async fn handle_client_with_emergency(
    conn: &Connection<'_>,
    emergency_inflight: &Arc<Semaphore>,
    frame: ClientFrame,
) -> bool {
    let heavy_inflight = Arc::new(Semaphore::new(LINK_MAX_HEAVY_INFLIGHT_RPCS));
    handle_client_inner(conn, emergency_inflight, &heavy_inflight, 0, frame).await
}

fn send_rate_limited(writer: &OutboundWriter, id: u64, detail: &'static str) -> bool {
    let result = RpcResult::Err(ErrorPayload::new(ErrorCode::RateLimited, detail));
    matches!(
        writer.try_send_control(ServerFrame::Response { id, result }),
        SendState::Sent
    )
}

pub(super) async fn handle_client_inner(
    conn: &Connection<'_>,
    emergency_inflight: &Arc<Semaphore>,
    heavy_inflight: &Arc<Semaphore>,
    sent_seq: u64,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => conn.writer.try_send_heartbeat_ack(ts, Vec::new()),
        ClientFrame::Request { id, command } => {
            // 重型读取在占用常规 `inflight` 槽位前快速 `try_acquire_owned`，超限立即拒回，
            // 防止慢重读排满 64 槽位饿死同连接的审批、提问与焦点等控制面请求。
            let heavy_permit = if crate::gateway::stream_budget::is_heavy_read_command(&command) {
                match Arc::clone(heavy_inflight).try_acquire_owned() {
                    Ok(permit) => Some(permit),
                    Err(_) => {
                        return send_rate_limited(conn.writer, id, "重型读取并发过多，请稍后重试");
                    }
                }
            } else {
                None
            };
            let emergency = matches!(command, Command::InterruptSession { .. } | Command::StopHub);
            let permits = if emergency {
                emergency_inflight
            } else {
                &conn.inflight
            };
            let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
                return send_rate_limited(conn.writer, id, "在途并发请求过多，请稍后重试");
            };
            if let Command::SetFocus {
                session_id,
                active,
                desktop,
                stream,
            } = command
            {
                let result = match conn.principal.as_ref() {
                    Some(principal) => match conn.state.auth.link(&principal.link_id).await {
                        Ok(_) => apply_focus(
                            conn, principal, session_id, active, desktop, stream, sent_seq,
                        ),
                        Err(err) => router::fail(err),
                    },
                    None => router::fail(ErrorCode::Unauthorized),
                };
                return send_inline_reply(conn, id, result, permit);
            }
            if let Some(principal) = conn.principal.as_ref() {
                conn.state
                    .focus
                    .confirm_takeover(conn.conn_id, &principal.link_id);
            }
            let writer = conn.writer.clone();
            let relay_reply = matches!(command, Command::UpdateHubSettings { .. })
                .then(|| writer.relay_replies.subscribe());
            let (conn_id, peer) = (conn.conn_id, conn.peer.to_owned());
            let (state, principal) = (Arc::clone(conn.state), conn.principal.clone());
            let mut cancel = conn.cancel_rx.clone();
            tokio::spawn(async move {
                let (_permit, _heavy_permit) = (permit, heavy_permit);
                let stop = matches!(command, Command::StopHub);
                let result = tokio::select! {
                    biased;
                    _ = async { let _ = cancel.wait_for(|flag| *flag).await; } => return,
                    result = router::dispatch(&state, conn_id, principal.as_ref(), &peer, command) => result,
                };
                if *cancel.borrow() {
                    return;
                }
                let stop = stop && matches!(&result, RpcResult::Ok(reply) if **reply == Reply::Ok);
                let frame = ServerFrame::Response { id, result };
                let sent = if stop {
                    let Some(auth_principal) = principal.as_ref() else {
                        return;
                    };
                    // 停机前复查 Link 仍有效且连接未取消，仅在响应确认写出且未被吊销后才触发停机。
                    if state.auth.link(&auth_principal.link_id).await.is_err() || *cancel.borrow() {
                        return;
                    }
                    let send = async {
                        let sent = tokio::select! {
                            biased;
                            _ = cancel.changed() => false,
                            sent = writer.send_and_wait(true, frame) => sent,
                        };
                        sent && state.auth.link(&auth_principal.link_id).await.is_ok()
                    };
                    state.stop_after_reply(send).await
                } else {
                    let send = async {
                        if relay_reply.is_some() {
                            writer.send_and_wait(true, frame).await
                        } else if emergency {
                            writer.send_control(frame).await
                        } else {
                            writer.send_data(frame).await
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return,
                        sent = send => sent,
                    }
                };
                if !sent && !*cancel.borrow() {
                    tracing::warn!(id, "发送请求响应失败，关闭连接");
                    writer.abort();
                }
            });
            true
        }
        frame @ ClientFrame::PairingSaved { .. } => {
            super::stream_handshake::confirm_saved(conn.state, conn.peer, frame).await
        }
        ClientFrame::Hello { .. } => true,
    }
}

/// 同步生效的指令优先无阻塞回包；数据队列满时转交独立任务等待，绝不卡死主循环。
fn send_inline_reply(
    conn: &Connection<'_>,
    id: u64,
    result: RpcResult,
    permit: OwnedSemaphorePermit,
) -> bool {
    let frame = ServerFrame::Response { id, result };
    match conn.writer.try_send_data(frame.clone()) {
        SendState::Sent => true,
        SendState::Closed => false,
        SendState::Full => {
            let writer = conn.writer.clone();
            let mut cancel = conn.cancel_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let sent = tokio::select! {
                    biased;
                    _ = cancel.changed() => return,
                    sent = writer.send_data(frame) => sent,
                };
                if !sent {
                    tracing::warn!(id, "发送请求响应失败，关闭连接");
                    writer.abort();
                }
            });
            true
        }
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
#[path = "stream_tests.rs"]
mod tests;
