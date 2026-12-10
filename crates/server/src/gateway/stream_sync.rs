//! 连接级权限变更同步、断线补齐与帧发送辅助。

use mesh_protocol::{ErrorCode, ErrorPayload, LinkLevel, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::{LinkChange, Principal};

/// 交错补齐单轮批大小，确保大积压重连期间不阻塞首屏 RPC 与心跳。
const CATCHUP_CHUNK_LIMIT: u32 = 200;

/// 告知对端拒绝原因并关闭连接。
pub(super) async fn reject(channel: &dyn Channel, error: ErrorPayload) {
    let _ = send_frame(channel, &ServerFrame::Rejected { error }).await;
    let _ = channel.close().await;
}

/// 编码并发送一帧服务端消息。
pub(super) async fn send_frame(channel: &dyn Channel, frame: &ServerFrame) -> bool {
    match serde_json::to_vec(frame) {
        Ok(bytes) => channel.send(bytes).await.is_ok(),
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}

/// 单批次交错补齐（每批最多 `CATCHUP_CHUNK_LIMIT` 条），避免阻塞首屏 RPC、心跳与即时踢下线。
#[allow(clippy::too_many_arguments)]
pub(super) async fn catch_up_step(
    channel: &dyn Channel,
    state: &AppState,
    cursor: u64,
    principal: &mut Option<Principal>,
    revocations: &mut Option<broadcast::Receiver<LinkChange>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    cancel_tx: &mut watch::Sender<bool>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> (u64, bool, bool) {
    if *shutdown_rx.borrow() {
        return (cursor, false, true);
    }
    if poll_revoked_now(state, principal, revocations, cancel_tx, cancel_rx).await {
        reject(channel, ErrorCode::Unauthorized.into()).await;
        return (cursor, false, true);
    }
    let batch = match state
        .store
        .list_events_since(cursor, CATCHUP_CHUNK_LIMIT)
        .await
    {
        Ok(batch) => batch,
        Err(err) => {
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
            _ = wait_self_revoked(state, principal, revocations, cancel_tx, cancel_rx) => {
                reject(channel, ErrorCode::Unauthorized.into()).await;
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

/// 处理主循环收到的 Link 撤销/权限变更广播，返回 `true` 表示连接应立即断开。
pub(super) async fn handle_link_change(
    channel: &dyn Channel,
    state: &AppState,
    principal: &mut Option<Principal>,
    change: Option<Result<LinkChange, broadcast::error::RecvError>>,
    revocations: &mut Option<broadcast::Receiver<LinkChange>>,
    cancel_tx: &mut watch::Sender<bool>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let cur_id = principal.as_ref().map(|p| p.link_id.as_str());
    match change {
        Some(Ok(LinkChange::Revoked(id))) if cur_id == Some(id.as_str()) => {
            reject(channel, ErrorCode::Unauthorized.into()).await;
            true
        }
        Some(Ok(LinkChange::LevelChanged { link_id, level }))
            if cur_id == Some(link_id.as_str()) =>
        {
            if let Some(p) = principal.as_mut() {
                apply_level_update(p, level, cancel_tx, cancel_rx);
            }
            false
        }
        Some(Err(broadcast::error::RecvError::Lagged(_))) => {
            let Some(p) = principal.as_mut() else {
                return false;
            };
            if let Ok(info) = state.auth.link(&p.link_id).await {
                apply_level_update(p, info.level, cancel_tx, cancel_rx);
                false
            } else {
                reject(channel, ErrorCode::Unauthorized.into()).await;
                true
            }
        }
        Some(Err(broadcast::error::RecvError::Closed)) => {
            *revocations = None;
            false
        }
        _ => false,
    }
}

fn level_rank(level: LinkLevel) -> u8 {
    match level {
        LinkLevel::Write => 0,
        LinkLevel::Admin => 1,
    }
}

/// 权限降级时立即取消全部在途 RPC 并轮换取消信号通道，防止降级前派发的高权 RPC 继续执行。
fn apply_level_update(
    principal: &mut Principal,
    new_level: LinkLevel,
    cancel_tx: &mut watch::Sender<bool>,
    cancel_rx: &mut watch::Receiver<bool>,
) {
    if level_rank(new_level) < level_rank(principal.level) {
        let _ = cancel_tx.send(true);
        (*cancel_tx, *cancel_rx) = watch::channel(false);
    }
    principal.level = new_level;
}

async fn poll_revoked_now(
    state: &AppState,
    principal: &mut Option<Principal>,
    revocations: &mut Option<broadcast::Receiver<LinkChange>>,
    cancel_tx: &mut watch::Sender<bool>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let (Some(rx), Some(p)) = (revocations.as_mut(), principal.as_mut()) else {
        return false;
    };
    loop {
        match rx.try_recv() {
            Ok(LinkChange::Revoked(id)) if id == p.link_id => return true,
            Ok(LinkChange::LevelChanged { link_id, level }) if link_id == p.link_id => {
                apply_level_update(p, level, cancel_tx, cancel_rx);
            }
            Ok(_) => continue,
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                match state.auth.link(&p.link_id).await {
                    Ok(info) => apply_level_update(p, info.level, cancel_tx, cancel_rx),
                    Err(_) => return true,
                }
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                *revocations = None;
                return false;
            }
            Err(broadcast::error::TryRecvError::Empty) => return false,
        }
    }
}

async fn wait_self_revoked(
    state: &AppState,
    principal: &mut Option<Principal>,
    revocations: &mut Option<broadcast::Receiver<LinkChange>>,
    cancel_tx: &mut watch::Sender<bool>,
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let (Some(rx), Some(p)) = (revocations.as_mut(), principal.as_mut()) else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        match rx.recv().await {
            Ok(LinkChange::Revoked(id)) if id == p.link_id => return,
            Ok(LinkChange::LevelChanged { link_id, level }) if link_id == p.link_id => {
                apply_level_update(p, level, cancel_tx, cancel_rx);
            }
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                match state.auth.link(&p.link_id).await {
                    Ok(info) => apply_level_update(p, info.level, cancel_tx, cancel_rx),
                    Err(_) => return,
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
