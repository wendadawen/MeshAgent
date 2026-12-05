//! 单条连接的握手、心跳、指令与按序号补齐的事件推送。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ClientFrame, EventEnvelope, PROTOCOL_VERSION, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::broadcast;

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::router;

/// 每次断线重连默认最大一次性补齐事件条数。
pub const DEFAULT_CATCHUP_LIMIT: u32 = 2000;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// 处理一条传输通道的完整生命周期。
pub(crate) async fn handle_connection(channel: Box<dyn Channel>, state: Arc<AppState>) {
    let Some(hello) = read_hello(channel.as_ref()).await else {
        let _ = channel.close().await;
        return;
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let _ = send_frame(
            channel.as_ref(),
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
                    channel.as_ref(),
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
    let latest_seq = match state.store.latest_seq().await {
        Ok(seq) => seq,
        Err(err) => {
            let _ = send_frame(
                channel.as_ref(),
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
        channel.as_ref(),
        &ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: state.info.clone(),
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
        last_sent = catch_up(channel.as_ref(), &state, since).await;
    }
    run_loop(channel.as_ref(), &state, principal, &mut events, last_sent).await;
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

async fn catch_up(channel: &dyn Channel, state: &AppState, since: u64) -> u64 {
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
                return cursor;
            }
        };
        if batch.is_empty() {
            return cursor;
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
                return envelope.seq;
            }
            cursor = envelope.seq;
        }
        if (batch.len() as u32) < DEFAULT_CATCHUP_LIMIT {
            return cursor;
        }
    }
}

async fn run_loop(
    channel: &dyn Channel,
    state: &AppState,
    principal: Option<Principal>,
    events: &mut Option<broadcast::Receiver<EventEnvelope>>,
    mut last_sent: u64,
) {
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
                        tracing::warn!("忽略无法解析的帧: {err}");
                        break;
                    }
                };
                if !handle_client(channel, state, principal.as_ref(), frame).await {
                    break;
                }
            }
            event = next_event(events) => {
                match event {
                    Some(Ok(envelope)) if envelope.seq > last_sent => {
                        if !send_frame(channel, &ServerFrame::Event { envelope: envelope.clone() }).await {
                            break;
                        }
                        last_sent = envelope.seq;
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(_))) => {
                        last_sent = catch_up(channel, state, last_sent).await;
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        *events = None;
                    }
                    Some(Ok(_)) | None => {}
                }
            }
        }
    }
}

async fn handle_client(
    channel: &dyn Channel,
    state: &AppState,
    principal: Option<&Principal>,
    frame: ClientFrame,
) -> bool {
    match frame {
        ClientFrame::Heartbeat { ts } => {
            send_frame(channel, &ServerFrame::HeartbeatAck { ts }).await
        }
        ClientFrame::Request { id, command } => {
            let result = router::dispatch(state, principal, command).await;
            send_frame(channel, &ServerFrame::Response { id, result }).await
        }
        ClientFrame::Hello { .. } => true,
    }
}

async fn next_event(
    events: &mut Option<broadcast::Receiver<EventEnvelope>>,
) -> Option<Result<EventEnvelope, broadcast::error::RecvError>> {
    match events.as_mut() {
        Some(rx) => Some(rx.recv().await),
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
