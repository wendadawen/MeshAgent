//! 单条连接的握手、心跳、并发指令分发、实时踢下线与按序号补齐的事件推送。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, ErrorPayload, EventEnvelope, PROTOCOL_VERSION, RpcResult, ServerFrame,
};
use mesh_transport::Channel;
use tokio::sync::{Semaphore, broadcast};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::router;

/// 每次断线重连默认最大一次性补齐事件条数。
pub const DEFAULT_CATCHUP_LIMIT: u32 = 2000;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// 单条连接允许同时在途的 RPC 请求上限，防止慢请求阻塞心跳/推流或打爆任务池。
const MAX_INFLIGHT_RPCS: usize = 32;

/// 处理一条传输通道的完整生命周期。
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    let channel: Arc<Box<dyn Channel>> = Arc::new(channel);
    let Some(hello) = read_hello(channel.as_ref().as_ref()).await else {
        let _ = channel.close().await;
        return;
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let _ = send_frame(
            channel.as_ref().as_ref(),
            &ServerFrame::AuthError {
                message: format!(
                    "协议版本不兼容，服务端为 {PROTOCOL_VERSION}，客户端为 {}",
                    hello.protocol_version
                ),
            },
        )
        .await;
        let _ = channel.close().await;
        return;
    }

    let principal = if let Some(token) = hello.token.as_deref() {
        match state.auth.authenticate(token).await {
            Ok(principal) => Some(principal),
            Err(err) => {
                let _ = send_frame(
                    channel.as_ref().as_ref(),
                    &ServerFrame::AuthError {
                        message: err.to_string(),
                    },
                )
                .await;
                let _ = channel.close().await;
                return;
            }
        }
    } else {
        None
    };

    let mut events = principal.as_ref().map(|_| state.sessions.subscribe());
    let mut revocations = principal
        .as_ref()
        .filter(|p| !p.is_local_admin)
        .map(|_| state.auth.subscribe_revocations());
    let latest_seq = match state.store.latest_seq().await {
        Ok(seq) => seq,
        Err(err) => {
            let _ = send_frame(
                channel.as_ref().as_ref(),
                &ServerFrame::AuthError {
                    message: err.to_string(),
                },
            )
            .await;
            let _ = channel.close().await;
            return;
        }
    };
    let device_id = principal.as_ref().map(|item| item.device_id.clone());
    if !send_frame(
        channel.as_ref().as_ref(),
        &ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: state.server_info().await,
            latest_seq,
            device_id,
        },
    )
    .await
    {
        let _ = channel.close().await;
        return;
    }

    let mut last_sent = latest_seq;
    if principal.is_some()
        && let Some(since) = hello.since_seq
        && since < latest_seq
    {
        let (cursor, alive) = catch_up(channel.as_ref().as_ref(), &state, since).await;
        if !alive {
            let _ = channel.close().await;
            return;
        }
        last_sent = cursor;
    }
    run_loop(
        &channel,
        &state,
        principal,
        &mut events,
        &mut revocations,
        last_sent,
    )
    .await;
    let _ = channel.close().await;
}

struct HelloParts {
    protocol_version: u16,
    token: Option<String>,
    since_seq: Option<u64>,
}

async fn read_hello(channel: &dyn Channel) -> Option<HelloParts> {
    let bytes = match tokio::time::timeout(HELLO_TIMEOUT, channel.recv()).await {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) | Ok(Err(_)) => return None,
        Err(_) => {
            let _ = send_frame(
                channel,
                &ServerFrame::AuthError {
                    message: "握手超时".into(),
                },
            )
            .await;
            return None;
        }
    };
    let frame = match serde_json::from_slice::<ClientFrame>(&bytes) {
        Ok(frame) => frame,
        Err(_) => {
            let _ = send_frame(
                channel,
                &ServerFrame::AuthError {
                    message: "无法解析握手帧".into(),
                },
            )
            .await;
            return None;
        }
    };
    match frame {
        ClientFrame::Hello {
            protocol_version,
            token,
            since_seq,
        } => Some(HelloParts {
            protocol_version,
            token: token.filter(|value| !value.is_empty()),
            since_seq,
        }),
        _ => {
            let _ = send_frame(
                channel,
                &ServerFrame::AuthError {
                    message: "需要先发送 Hello".into(),
                },
            )
            .await;
            None
        }
    }
}

async fn catch_up(channel: &dyn Channel, state: &AppState, since: u64) -> (u64, bool) {
    let mut cursor = since;
    loop {
        let batch = match state
            .store
            .list_events_since(cursor, DEFAULT_CATCHUP_LIMIT)
            .await
        {
            Ok(batch) => batch,
            Err(err) => {
                tracing::warn!("补齐事件失败: {err}");
                return (cursor, true);
            }
        };
        if batch.is_empty() {
            return (cursor, true);
        }
        for envelope in &batch {
            if !send_frame(
                channel,
                &ServerFrame::Event {
                    envelope: envelope.clone(),
                },
            )
            .await
            {
                return (cursor, false);
            }
            cursor = envelope.seq;
        }
        if (batch.len() as u32) < DEFAULT_CATCHUP_LIMIT {
            return (cursor, true);
        }
    }
}

async fn run_loop(
    channel: &Arc<Box<dyn Channel>>,
    state: &Arc<AppState>,
    principal: Option<Principal>,
    events: &mut Option<broadcast::Receiver<EventEnvelope>>,
    revocations: &mut Option<broadcast::Receiver<String>>,
    mut last_sent: u64,
) {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS));
    let device_id = principal.as_ref().map(|p| p.device_id.clone());
    loop {
        tokio::select! {
            incoming = channel.recv() => {
                let bytes = match incoming {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) | Err(_) => break,
                };
                let frame = match serde_json::from_slice::<ClientFrame>(&bytes) {
                    Ok(frame) => frame,
                    Err(err) => {
                        // 较新的 Link 可能发来本 Hub 不认识的指令：回复错误而不是断线，避免重连死循环。
                        if let Some(id) = request_id(&bytes) {
                            tracing::warn!("不支持的指令: {err}");
                            let result = RpcResult::Err(ErrorPayload::new(
                                "unsupported",
                                "当前 Hub 版本不支持该操作，请更新 Hub",
                            ));
                            if send_frame(channel.as_ref().as_ref(), &ServerFrame::Response { id, result }).await {
                                continue;
                            }
                        } else {
                            tracing::warn!("无法解析的帧，断开连接: {err}");
                        }
                        break;
                    }
                };
                if !handle_client(channel, state, principal.as_ref(), &inflight, frame).await {
                    break;
                }
            }
            event = next_broadcast(events) => {
                match event {
                    Some(Ok(envelope)) if envelope.seq > last_sent => {
                        if !send_frame(channel.as_ref().as_ref(), &ServerFrame::Event { envelope: envelope.clone() }).await {
                            break;
                        }
                        last_sent = envelope.seq;
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        tracing::debug!(skipped, "客户端事件通道滞后，转为数据库补齐");
                        let (cursor, alive) = catch_up(channel.as_ref().as_ref(), state, last_sent).await;
                        if !alive {
                            break;
                        }
                        last_sent = cursor;
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        *events = None;
                    }
                    Some(Ok(_)) | None => {}
                }
            }
            revoked = next_broadcast(revocations) => {
                match revoked {
                    Some(Ok(id)) if device_id.as_deref() == Some(id.as_str()) => {
                        let _ = send_frame(
                            channel.as_ref().as_ref(),
                            &ServerFrame::AuthError { message: "当前设备凭证已被撤销".into() },
                        ).await;
                        break;
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        *revocations = None;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_client(
    channel: &Arc<Box<dyn Channel>>,
    state: &Arc<AppState>,
    principal: Option<&Principal>,
    inflight: &Arc<Semaphore>,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => {
            send_frame(channel.as_ref().as_ref(), &ServerFrame::HeartbeatAck { ts }).await
        }
        ClientFrame::Request { id, command } => {
            // 并发执行 RPC，避免耗时指令（如探测全部厂商）阻塞同连接的心跳与实时流式推送。
            let Ok(permit) = Arc::clone(inflight).acquire_owned().await else {
                return false;
            };
            let channel = Arc::clone(channel);
            let state = Arc::clone(state);
            let principal = principal.cloned();
            tokio::spawn(async move {
                let _permit = permit;
                let result = router::dispatch(&state, principal.as_ref(), command).await;
                let _ = send_frame(
                    channel.as_ref().as_ref(),
                    &ServerFrame::Response { id, result },
                )
                .await;
            });
            true
        }
        ClientFrame::Hello { .. } => true,
    }
}

/// 从无法完整解析的请求帧里取出 `id`，以便仍能对它回复错误。
fn request_id(bytes: &[u8]) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    (value.get("frame")?.as_str()? == "request")
        .then(|| value.get("id")?.as_u64())
        .flatten()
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
