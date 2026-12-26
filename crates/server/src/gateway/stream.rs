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
use crate::gateway::router;
use crate::gateway::stream_handshake::{SyncCursor, UnauthGuard, handshake};
use crate::gateway::stream_sync::{
    CatchupPage, ChildSessionCache, OutboundWriter, SendState, control_events,
    is_stream_body_event, reject, wait_revoked,
};

/// 已认证连接读空闲超时（远大于 20s/30s 心跳周期，清理僵尸半开连接）。
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 拒帧关闭前最长等待时间，防止写阻塞连接拖住焦点回收与连接退出。
const REJECT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// 单条连接允许同时在途的常规 RPC 请求上限（仅用于未认证连接兜底）。
const MAX_INFLIGHT_RPCS: usize = 64;
/// 紧急控制指令（中断会话、停止 Hub）的独立并发槽位上限，避免被常规慢请求饿死同时防滥用。
pub(super) const MAX_EMERGENCY_INFLIGHT_RPCS: usize = 16;

/// 处理一条传输通道的完整生命周期。
#[cfg(test)]
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    handle_connection_with_cancel(channel, state, None).await;
}

/// 处理一条传输通道的完整生命周期，并支持外部取消信号（如热切/清空 `relay_url` 时立即断开旧中继通道）。
pub(crate) async fn handle_connection_with_cancel(
    channel: Box<dyn Channel>,
    state: Arc<AppState>,
    extra_cancel: Option<watch::Receiver<bool>>,
) {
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
    let conn_id = uuid::Uuid::new_v4();
    let (superseded_rx, inflight, emergency_inflight) =
        if let Some(principal) = hs.principal.as_ref() {
            match state.focus.register_conn(conn_id, &principal.link_id) {
                Some(reg) => (
                    Some(reg.superseded_rx),
                    reg.inflight,
                    reg.emergency_inflight,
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
                None,
                Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS)),
                Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS)),
            )
        };
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    if !writer.send_and_wait(true, hs.welcome).await {
        state.focus.remove(conn_id);
        writer.abort();
        drop(writer);
        let _ = channel.close().await;
        let _ = writer_task.await;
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
        emergency_inflight,
        superseded_rx,
        extra_cancel,
    };
    run_loop(conn, loop_ctx).await;
    drop(hs.unauth_permit);
    state.focus.remove(conn_id);
    let _ = cancel_tx.send(true);
    // 等全部附着请求退出后回收，避免并发提交把已断开连接的流重新插入。
    cancel_tx.closed().await;
    state.web_preview.detach_for_conn(conn_id).await;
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
    emergency_inflight: Arc<Semaphore>,
    superseded_rx: Option<watch::Receiver<bool>>,
    extra_cancel: Option<watch::Receiver<bool>>,
}

async fn run_loop(conn: Connection<'_>, ctx: LoopContext) {
    let LoopContext {
        mut events,
        mut ephemeral,
        revocations,
        mut child_cache,
        mut sync,
        emergency_inflight,
        mut superseded_rx,
        mut extra_cancel,
    } = ctx;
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
    let mut unauth = UnauthGuard::new(principal.is_some());
    // 显式读空闲截止时刻：仅收到对端入站帧时顺延，防止高频出站事件掩盖半开僵尸连接。
    let mut idle_deadline = tokio::time::Instant::now() + CONN_IDLE_TIMEOUT;
    let mut controls = std::collections::VecDeque::new();
    let mut prefer_sync = false;
    let mut frames_enabled = false;
    let mut catchup = CatchupPage::default();
    if sync.force_resync {
        catchup.schedule_resync(sync.catchup_until.unwrap_or(sync.last_sent));
        sync.force_resync = false;
    }

    loop {
        if *shutdown_rx.borrow()
            || extra_cancel.as_ref().is_some_and(|rx| *rx.borrow())
            || superseded_rx.as_ref().is_some_and(|rx| *rx.borrow())
        {
            writer.abort();
            break;
        }
        let can_send_data = writer.has_data_capacity();
        let catching_up = catchup.has_pending_resync()
            || sync
                .catchup_until
                .is_some_and(|target| sync.last_sent < target);
        // 只在持久流确有可处理事件时让行，否则连续的瞬态通知会卡到下一条聊天事件才发送。
        let allow_controls = !prefer_sync
            || (!catching_up && events.as_ref().is_none_or(broadcast::Receiver::is_empty));
        let enable_frames = !catching_up && principal.is_some();
        if frames_enabled != enable_frames {
            frames_enabled = enable_frames;
            writer.set_frames(enable_frames.then(|| Arc::clone(&frames)));
        }
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                writer.abort();
                break;
            }
            _ = wait_watch_true(&mut extra_cancel) => {
                writer.abort();
                break;
            }
            _ = wait_watch_true(&mut superseded_rx) => {
                state.focus.remove(conn.conn_id);
                reject_with_timeout(
                    writer,
                    ErrorPayload::new(ErrorCode::Disconnected, "同设备已在其他连接上线"),
                )
                .await;
                break;
            }
            _ = &mut revoked => {
                // 先移除焦点再有界等待拒绝帧写出，杜绝写阻塞撤销连接误压制移动端通知。
                state.focus.remove(conn.conn_id);
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => writer.abort(),
                    _ = reject_with_timeout(writer, ErrorCode::Unauthorized.into()) => {}
                }
                break;
            }
            _ = writer.closed() => break,
            _ = unauth.wait_deadline() => {
                reject_with_timeout(writer, ErrorCode::Timeout.into()).await;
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
                match unauth.decode_frame(&bytes, writer).await {
                    Ok(Some(frame)) => {
                        if !handle_client_with_emergency(&conn, &emergency_inflight, frame).await {
                            break;
                        }
                    }
                    Ok(None) => continue,
                    Err(()) => break,
                }
            }
            alive = writer.wait_data_capacity(), if !can_send_data => {
                if !alive {
                    break;
                }
            }
            _ = async {}, if can_send_data && !controls.is_empty() && allow_controls => {
                if let Some(event) = controls.front()
                    && frames.forward_control(event, |envelope| matches!(
                        writer.try_send_data(ServerFrame::Event { envelope }), SendState::Sent
                    )) {
                    controls.pop_front();
                    prefer_sync = true;
                }
            }
            control = next_broadcast(&mut ephemeral), if can_send_data && controls.is_empty() && allow_controls => {
                match control {
                    Err(broadcast::error::RecvError::Closed) => ephemeral = None,
                    event => controls.extend(control_events(&frames, event)),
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
                    break;
                }
                settle_catchup_step(&mut catchup, &mut sync, cursor, done);
            }
            event = next_broadcast(&mut events), if !catching_up && can_send_data => {
                prefer_sync = false;
                match event {
                    Ok(mut envelope) if envelope.seq > sync.last_sent => {
                        let seq = envelope.seq;
                        match child_cache.should_skip_for_link(state, &envelope).await {
                            Ok(true) => {
                                sync.last_sent = seq;
                                continue;
                            }
                            Ok(false) => {}
                            Err(err) => {
                                tracing::warn!(
                                    seq,
                                    "校验事件归属失败，转为数据库补齐而不跳过正文: {err}"
                                );
                                sync.catchup_until = Some(seq);
                                continue;
                            }
                        }
                        if is_stream_body_event(&envelope.event)
                            && state
                                .focus
                                .should_skip_body_stream(conn.conn_id, envelope.session_id.as_deref())
                        {
                            sync.last_sent = seq;
                            continue;
                        }
                        state.focus.apply_suppress_notify(conn.conn_id, &mut envelope);
                        match writer.try_send_data(ServerFrame::Event { envelope }) {
                            SendState::Sent => sync.last_sent = seq,
                            SendState::Full => sync.catchup_until = Some(seq),
                            SendState::Closed => break,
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
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => events = None,
                    Ok(_) => {}
                }
            }
        }
    }
}

fn is_emergency_command(command: &Command) -> bool {
    matches!(
        command,
        Command::InterruptSession { .. } | Command::InterruptSessionAll { .. } | Command::StopHub
    )
}

#[cfg(test)]
async fn handle_client(conn: &Connection<'_>, frame: ClientFrame) -> bool {
    let emergency_inflight = Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS));
    handle_client_with_emergency(conn, &emergency_inflight, frame).await
}

pub(super) async fn handle_client_with_emergency(
    conn: &Connection<'_>,
    emergency_inflight: &Arc<Semaphore>,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => conn.writer.try_send_heartbeat_ack(ts),
        ClientFrame::Request { id, command } => {
            let emergency = is_emergency_command(&command);
            let permits = if emergency {
                emergency_inflight
            } else {
                &conn.inflight
            };
            let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
                let result = RpcResult::Err(ErrorPayload::new(
                    ErrorCode::RateLimited,
                    "在途并发请求过多，请稍后重试",
                ));
                return matches!(
                    conn.writer
                        .try_send_control(ServerFrame::Response { id, result }),
                    SendState::Sent
                );
            };
            // `SetFocus` 仅在限流与未撤销校验通过后，由连接主循环按序生效并回包，
            // 彻底消除异步并发乱序覆写与限流/撤销请求的预污染。
            if let Command::SetFocus {
                session_id,
                active,
                desktop,
                stream,
            } = command
            {
                let result = match conn.principal.as_ref() {
                    Some(principal) => match conn.state.auth.link(&principal.link_id).await {
                        Ok(_) => {
                            if let Err(err) = validate_focus_args(session_id.as_deref(), &stream) {
                                router::fail(err)
                            } else if conn.state.focus.set_for_link(
                                conn.conn_id,
                                &principal.link_id,
                                session_id,
                                active,
                                desktop,
                                stream,
                            ) {
                                router::ok(Reply::Ok)
                            } else {
                                router::fail(ErrorPayload::new(
                                    ErrorCode::Disconnected,
                                    "当前连接已被同设备的新连接取代",
                                ))
                            }
                        }
                        Err(err) => router::fail(err),
                    },
                    None => router::fail(ErrorCode::Unauthorized),
                };
                return send_inline_reply(conn, id, result, permit);
            }
            let writer = conn.writer.clone();
            let conn_id = conn.conn_id;
            let peer = conn.peer.to_owned();
            let state = Arc::clone(conn.state);
            let principal = conn.principal.clone();
            let mut cancel = conn.cancel_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if *cancel.borrow() {
                    return;
                }
                let stop = matches!(command, Command::StopHub);
                let result = tokio::select! {
                    biased;
                    _ = cancel.changed() => return,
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
                } else if emergency {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return,
                        sent = writer.send_control(frame) => sent,
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return,
                        sent = writer.send_data(frame) => sent,
                    }
                };
                if !sent && !*cancel.borrow() {
                    tracing::warn!(id, "发送请求响应失败，关闭连接");
                    writer.abort();
                }
            });
            true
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

/// 结算单步补齐结果：仅在真正完成且无待下发 `StreamResync` 时重置补齐页，
/// 避免 `force_resync` 遇到 `data_tx` 满槽返回 `done = false` 时被 `last_sent >= target` 误清空。
fn settle_catchup_step(
    catchup: &mut CatchupPage<'_>,
    sync: &mut SyncCursor,
    cursor: u64,
    done: bool,
) {
    sync.last_sent = cursor;
    if done
        || (!catchup.has_pending_resync()
            && sync
                .catchup_until
                .is_some_and(|target| sync.last_sent >= target))
    {
        if let Some(raw) = sync.initial_raw_seq.take() {
            sync.last_sent = sync.last_sent.max(raw);
        }
        *catchup = CatchupPage::default();
        sync.catchup_until = None;
    }
}

async fn reject_with_timeout(writer: &OutboundWriter, error: ErrorPayload) {
    if tokio::time::timeout(REJECT_CLOSE_TIMEOUT, writer.reject_and_close(error))
        .await
        .is_err()
    {
        writer.abort();
    }
}

async fn wait_watch_true(rx: &mut Option<watch::Receiver<bool>>) {
    let Some(receiver) = rx.as_mut() else {
        return std::future::pending().await;
    };
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

fn validate_focus_args(
    session_id: Option<&str>,
    stream: &StreamFilter,
) -> Result<(), ErrorPayload> {
    if let Some(sid) = session_id
        && !sid.is_empty()
    {
        router::validate_id(sid, "会话 ID")?;
    }
    if let StreamFilter::Session { session_id: sid } = stream
        && !sid.is_empty()
    {
        router::validate_id(sid, "会话 ID")?;
    }
    Ok(())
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
