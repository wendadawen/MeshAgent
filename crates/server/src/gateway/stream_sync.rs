//! 配对撤销、断线补齐与帧发送辅助。

use mesh_protocol::{ErrorCode, ErrorPayload, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::{AuthService, Principal};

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
pub(super) async fn catch_up_step(
    channel: &dyn Channel,
    state: &AppState,
    cursor: u64,
    mut revoked: std::pin::Pin<&mut impl Future<Output = ()>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> (u64, bool, bool) {
    if *shutdown_rx.borrow() {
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
            _ = &mut revoked => {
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

/// 只关心本连接。广播滞后时以持久化记录为准，避免漏掉对本机的撤销。
pub(super) async fn wait_revoked(
    auth: &AuthService,
    principal: Option<&Principal>,
    mut rx: broadcast::Receiver<String>,
) {
    let Some(principal) = principal else {
        return std::future::pending().await;
    };
    loop {
        match rx.recv().await {
            Ok(id) if id == principal.link_id => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if auth.link(&principal.link_id).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}
