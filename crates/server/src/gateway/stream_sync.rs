//! 配对撤销、断线补齐与帧发送辅助。

use std::collections::HashMap;

use mesh_protocol::{ErrorCode, ErrorPayload, Event, EventEnvelope, RpcResult, ServerFrame};
use mesh_transport::Channel;
use tokio::sync::{broadcast, watch};

use crate::gateway::AppState;
use crate::gateway::auth::{AuthService, Principal};

/// 交错补齐单轮批大小，确保大积压重连期间不阻塞首屏 RPC 与心跳。
const CATCHUP_CHUNK_LIMIT: u32 = 200;
const CHILD_CACHE_CAP: usize = 512;

/// 单连接级子会话归属缓存：全局流仅推送子会话的状态、审批、提问与协作进度，
/// 不广播其海量正文与工具输出（展开子轮次本就走 `get_collab_turn_events` 按需拉取），
/// 从根源消除多子代理并发时把移动/中继通道灌满并堵死心跳的队头阻塞。
#[derive(Default)]
pub(super) struct ChildSessionCache {
    entries: HashMap<String, bool>,
}

impl ChildSessionCache {
    pub(super) async fn should_skip_for_link(
        &mut self,
        state: &AppState,
        envelope: &EventEnvelope,
    ) -> bool {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.record(&session.id, session.parent_id.is_some());
            return false;
        }
        if !is_heavy_session_body_event(&envelope.event) {
            return false;
        }
        let Some(sid) = envelope.session_id.as_deref() else {
            return false;
        };
        if let Some(&is_child) = self.entries.get(sid) {
            return is_child;
        }
        let is_child = state
            .sessions
            .get_session(sid)
            .await
            .ok()
            .is_some_and(|session| session.parent_id.is_some());
        self.record(sid, is_child);
        is_child
    }

    fn record(&mut self, sid: &str, is_child: bool) {
        if self.entries.len() >= CHILD_CACHE_CAP && !self.entries.contains_key(sid) {
            self.entries.clear();
        }
        self.entries.insert(sid.to_owned(), is_child);
    }
}

/// 属于子会话高吞吐正文/工具流水，仅在按需展开子轮次时从数据库回放，不占全局实时通道。
pub(super) fn is_heavy_session_body_event(event: &Event) -> bool {
    matches!(
        event,
        Event::TextDelta { .. }
            | Event::ThinkingDelta { .. }
            | Event::StreamRollback { .. }
            | Event::ToolStarted { .. }
            | Event::ToolFinished { .. }
            | Event::UserMessage { .. }
            | Event::UserSteered { .. }
    )
}

/// 从实时通道合并取出当前批次事件：
/// 1) 过滤掉不属于本连接的 `WebScreencastFrame`，避免把单设备网页实况灌给其它在线端；
/// 2) 同一 `tab_id` 积压多帧时只保留最新一帧，彻底消除慢网/中继下的画面积压与队头阻塞。
async fn collect_latest_ephemeral(
    state: &AppState,
    conn_id: uuid::Uuid,
    first: EventEnvelope,
    rx: &mut Option<broadcast::Receiver<EventEnvelope>>,
) -> Vec<EventEnvelope> {
    let mut batch = vec![first];
    if let Some(receiver) = rx.as_mut() {
        for _ in 0..64 {
            match receiver.try_recv() {
                Ok(env) => batch.push(env),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => {
                    *rx = None;
                    break;
                }
            }
        }
    }
    let mut out: Vec<EventEnvelope> = Vec::with_capacity(batch.len());
    let mut latest_frame_idx: HashMap<String, usize> = HashMap::new();
    for env in batch {
        if let Event::WebScreencastFrame { ref tab_id, .. } = env.event {
            if !state.web_preview.owns_tab(conn_id, tab_id).await {
                continue;
            }
            if let Some(&pos) = latest_frame_idx.get(tab_id) {
                out[pos] = env;
            } else {
                latest_frame_idx.insert(tab_id.clone(), out.len());
                out.push(env);
            }
        } else {
            out.push(env);
        }
    }
    out
}

pub(super) async fn forward_latest_ephemeral(
    channel: &dyn Channel,
    state: &AppState,
    conn_id: uuid::Uuid,
    first: EventEnvelope,
    rx: &mut Option<broadcast::Receiver<EventEnvelope>>,
) -> bool {
    for envelope in collect_latest_ephemeral(state, conn_id, first, rx).await {
        if !send_frame(channel, ServerFrame::Event { envelope }).await {
            return false;
        }
    }
    true
}

/// 告知对端拒绝原因并关闭连接。
pub(super) async fn reject(channel: &dyn Channel, error: ErrorPayload) {
    let _ = send_frame(channel, ServerFrame::Rejected { error }).await;
    let _ = channel.close().await;
}

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;

struct FrameBuffer {
    bytes: Vec<u8>,
    budget: usize,
}

impl std::io::Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.budget - self.bytes.len() {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_frame(mut frame: ServerFrame, budget: usize) -> serde_json::Result<Option<Vec<u8>>> {
    let mut buf = FrameBuffer {
        bytes: Vec::new(),
        budget,
    };
    let mut retried = false;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes)),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                match &mut frame {
                    ServerFrame::Event { envelope } => {
                        if !retried && let Event::QueueUpdated { queue } = &mut envelope.event {
                            for image in queue.iter_mut().flat_map(|msg| &mut msg.images) {
                                image.data_base64.clear();
                            }
                        } else {
                            tracing::warn!(seq = envelope.seq, "跳过超过单帧传输上限的事件");
                            return Ok(None);
                        }
                    }
                    ServerFrame::Response { result, .. } if !retried => {
                        *result = RpcResult::Err(ErrorPayload::new(
                            ErrorCode::Workspace,
                            "响应内容超过单帧传输上限",
                        ));
                    }
                    _ => return Err(err),
                }
                retried = true;
                buf.bytes.clear();
            }
            Err(err) => return Err(err),
        }
    }
}

/// 仅超大事件允许跳过并推进游标；真实传输失败仍需断开连接。
pub(super) async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match encode_frame(frame, FRAME_BUDGET) {
        Ok(Some(bytes)) => channel.send(bytes).await.is_ok(),
        Ok(None) => true,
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
    child_cache: &mut ChildSessionCache,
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
    let done = (batch.len() as u32) < CATCHUP_CHUNK_LIMIT;
    for envelope in batch {
        let seq = envelope.seq;
        if child_cache.should_skip_for_link(state, &envelope).await {
            next_cursor = seq;
            continue;
        }
        let frame = ServerFrame::Event { envelope };
        let sent = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => false,
            _ = &mut revoked => {
                reject(channel, ErrorCode::Unauthorized.into()).await;
                return (next_cursor, false, true);
            }
            ok = send_frame(channel, frame) => ok,
        };
        if !sent {
            return (next_cursor, false, true);
        }
        next_cursor = seq;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{EventEnvelope, ImageAttachment, QueuedMessage};

    fn event(event: Event) -> ServerFrame {
        ServerFrame::Event {
            envelope: EventEnvelope {
                seq: 47,
                ts: 0,
                session_id: None,
                event,
            },
        }
    }

    #[test]
    fn oversized_queue_keeps_cursor_and_image_metadata_and_other_events_can_be_skipped() {
        let frame = event(Event::QueueUpdated {
            queue: vec![QueuedMessage {
                id: "q".into(),
                text: "正文".into(),
                queued_at: 2,
                images: vec![ImageAttachment {
                    name: "图.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "a".repeat(1024),
                }],
            }],
        });
        let bytes = encode_frame(frame, 512).unwrap().unwrap();
        let ServerFrame::Event { envelope } = serde_json::from_slice(&bytes).unwrap() else {
            unreachable!()
        };
        assert_eq!(envelope.seq, 47);
        let Event::QueueUpdated { queue } = envelope.event else {
            unreachable!()
        };
        assert_eq!(queue[0].images[0].name, "图.png");
        assert!(queue[0].images[0].data_base64.is_empty());
        assert!(
            encode_frame(event(Event::BgTasksChanged), 1)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn oversized_response_returns_small_error_with_original_id() {
        let frame = ServerFrame::Response {
            id: 92,
            result: RpcResult::Err(ErrorPayload::new(ErrorCode::Storage, "\0".repeat(128))),
        };
        let bytes = encode_frame(frame, 256).unwrap().unwrap();
        assert!(
            matches!(serde_json::from_slice(&bytes).unwrap(), ServerFrame::Response { id: 92, result: RpcResult::Err(err) } if err.code == ErrorCode::Workspace && err.detail == "响应内容超过单帧传输上限")
        );
    }

    #[tokio::test]
    async fn child_session_heavy_body_events_are_skipped_while_control_and_top_level_pass()
    -> Result<(), String> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let now = chrono::Utc::now().timestamp_millis();
        let make_session = |id: &str, parent_id: Option<&str>| mesh_protocol::Session {
            id: id.into(),
            title: id.into(),
            provider: mesh_protocol::ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_models: std::collections::BTreeMap::new(),
            cwd: Some("/tmp".into()),
            permission: mesh_protocol::PermissionMode::Auto,
            status: mesh_protocol::SessionStatus::Idle,
            external_id: None,
            context_used: None,
            context_limit: 0,
            parent_id: parent_id.map(str::to_owned),
            created_at: now,
            updated_at: now,
            archived: false,
            pinned_at: None,
            unread: false,
            process_alive: false,
        };
        let parent = make_session("parent-1", None);
        let child = make_session("child-1", Some("parent-1"));
        state
            .store
            .save_session(&parent)
            .await
            .map_err(|e| e.to_string())?;
        state
            .store
            .save_session(&child)
            .await
            .map_err(|e| e.to_string())?;

        let mut cache = ChildSessionCache::default();
        let env = |sid: &str, ev: Event| EventEnvelope {
            seq: 1,
            ts: now,
            session_id: Some(sid.into()),
            event: ev,
        };
        assert!(
            cache
                .should_skip_for_link(
                    &state,
                    &env("child-1", Event::TextDelta { text: "hi".into() })
                )
                .await
        );
        assert!(
            cache
                .should_skip_for_link(
                    &state,
                    &env(
                        "child-1",
                        Event::ToolFinished {
                            call_id: "c1".into(),
                            ok: true,
                            output_summary: "big".into(),
                            input_summary: None,
                        },
                    ),
                )
                .await
        );
        assert!(
            !cache
                .should_skip_for_link(
                    &state,
                    &env(
                        "child-1",
                        Event::TurnFinished {
                            turn_id: "t1".into(),
                            ok: true,
                            interrupted: false,
                            error: None,
                            duration_ms: 10,
                            wait_ms: 0,
                            model: None,
                            provider: None,
                            usage: None,
                        },
                    ),
                )
                .await
        );
        assert!(
            !cache
                .should_skip_for_link(
                    &state,
                    &env("parent-1", Event::TextDelta { text: "ok".into() })
                )
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn ephemeral_forwarder_drops_unowned_frames_and_keeps_only_non_frame_control_events()
    -> Result<(), String> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let conn_id = uuid::Uuid::new_v4();
        let (tx, rx) = broadcast::channel(8);
        let mut rx_opt = Some(rx);
        let first = EventEnvelope {
            seq: 0,
            ts: 1,
            session_id: Some("s1".into()),
            event: Event::WebScreencastFrame {
                tab_id: "other-tab".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: "stale".into(),
                width: 800,
                height: 600,
            },
        };
        let _ = tx.send(EventEnvelope {
            seq: 0,
            ts: 2,
            session_id: Some("s1".into()),
            event: Event::WebTargetsChanged {
                owner_id: "s1".into(),
                active_target_id: Some("t1".into()),
            },
        });
        let out = collect_latest_ephemeral(&state, conn_id, first, &mut rx_opt).await;
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].event, Event::WebTargetsChanged { .. }));
        Ok(())
    }
}
