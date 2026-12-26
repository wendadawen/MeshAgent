//! 服务端出站帧序列化预算控制与超限结构化降级（绝不静默丢弃事件并推进游标）。

use mesh_protocol::{ErrorCode, ErrorPayload, Event, Reply, RpcResult, ServerFrame};
use mesh_transport::Channel;

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
pub(super) const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;
const INITIAL_FRAME_BUF_CAPACITY: usize = 4096;
const DEGRADED_TOOL_TEXT_BYTES: usize = 16 * 1024;
const DEGRADED_TOOL_SUFFIX: &str = "\n…（输出超过单帧传输上限，已截断）";

struct FrameBuffer {
    bytes: Option<Vec<u8>>,
    len: usize,
    budget: usize,
}

impl std::io::Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.budget - self.len {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.len += bytes.len();
        if let Some(buf) = &mut self.bytes {
            buf.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn truncate_with_suffix(text: &mut String, max_bytes: usize, suffix: &str) -> bool {
    let prefix_len = crate::util::truncate_utf8(text, max_bytes).len();
    if prefix_len == text.len() {
        return false;
    }
    text.truncate(prefix_len);
    text.push_str(suffix);
    true
}

fn degrade_oversized_event(event: &mut Event) -> bool {
    let mut changed = false;
    match event {
        Event::QueueUpdated { queue, .. } => {
            for image in queue.iter_mut().flat_map(|msg| &mut msg.images) {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
        }
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            for image in images {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
        }
        Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } => {
            changed |= truncate_with_suffix(
                output_summary,
                DEGRADED_TOOL_TEXT_BYTES,
                DEGRADED_TOOL_SUFFIX,
            );
            if let Some(input) = input_summary.as_mut() {
                changed |=
                    truncate_with_suffix(input, DEGRADED_TOOL_TEXT_BYTES, DEGRADED_TOOL_SUFFIX);
            }
        }
        _ => {}
    }
    changed
}

fn degrade_oversized_reply(reply: &mut Reply) -> bool {
    let mut changed = false;
    match reply {
        Reply::SessionHistoryPage { events, .. } => {
            for env in events {
                changed |= degrade_oversized_event(&mut env.event);
            }
        }
        Reply::SessionDetail { events, queue, .. } => {
            for env in events {
                changed |= degrade_oversized_event(&mut env.event);
            }
            for image in queue.iter_mut().flat_map(|msg| &mut msg.images) {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
        }
        _ => {}
    }
    changed
}

pub(super) fn fit_frame(
    mut frame: ServerFrame,
    budget: usize,
    keep_bytes: bool,
) -> serde_json::Result<Option<Vec<u8>>> {
    let mut buf = FrameBuffer {
        bytes: keep_bytes.then(|| Vec::with_capacity(INITIAL_FRAME_BUF_CAPACITY.min(budget))),
        len: 0,
        budget,
    };
    let mut stage = 0u8;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes.unwrap_or_default())),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                match &mut frame {
                    ServerFrame::Event { envelope } => {
                        if stage == 0 && degrade_oversized_event(&mut envelope.event) {
                            stage = 1;
                        } else if stage <= 1 && keep_bytes && envelope.seq > 0 {
                            let latest_seq = envelope.seq;
                            tracing::warn!(
                                seq = latest_seq,
                                "单条事件超过传输上限，改发 StreamResync 避免静默丢帧"
                            );
                            frame = ServerFrame::StreamResync { latest_seq };
                            stage = 2;
                        } else {
                            return Ok(None);
                        }
                    }
                    ServerFrame::StreamResync { .. } => return Ok(None),
                    ServerFrame::Response { result, .. } if stage == 0 => {
                        if let RpcResult::Ok(reply) = result
                            && degrade_oversized_reply(reply)
                        {
                            stage = 1;
                        } else {
                            *result = RpcResult::Err(ErrorPayload::new(
                                ErrorCode::Workspace,
                                "响应内容超过单帧传输上限",
                            ));
                            stage = 2;
                        }
                    }
                    ServerFrame::Response { result, .. } if stage == 1 => {
                        *result = RpcResult::Err(ErrorPayload::new(
                            ErrorCode::Workspace,
                            "响应内容超过单帧传输上限",
                        ));
                        stage = 2;
                    }
                    _ => return Err(err),
                }
                buf.len = 0;
                if let Some(bytes) = &mut buf.bytes {
                    bytes.clear();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 真实传输失败或编解码报错均返回 `false` 断开连接；超限帧经 `fit_frame` 降级或转 `StreamResync`。
pub(super) async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match fit_frame(frame, FRAME_BUDGET, true) {
        Ok(Some(bytes)) => channel.send(bytes).await.is_ok(),
        Ok(None) => true,
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::{EventEnvelope, ImageAttachment};

    #[test]
    fn degrades_oversized_history_page_instead_of_locking_out() {
        let huge = EventEnvelope {
            seq: 1,
            ts: 1,
            session_id: Some("s1".into()),
            event: Event::UserMessage {
                text: "hi".into(),
                images: vec![ImageAttachment {
                    name: "big.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: "A".repeat(4096),
                }],
            },
        };
        let frame = ServerFrame::Response {
            id: 7,
            result: RpcResult::Ok(Box::new(Reply::SessionHistoryPage {
                events: vec![huge],
                has_more: false,
            })),
        };
        let bytes = fit_frame(frame, 1024, true).ok().flatten().unwrap();
        let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
        let ServerFrame::Response {
            result: RpcResult::Ok(reply),
            ..
        } = decoded
        else {
            panic!("oversized history page should degrade instead of failing");
        };
        let Reply::SessionHistoryPage { events, .. } = *reply else {
            panic!("expected SessionHistoryPage");
        };
        let Event::UserMessage { images, .. } = &events[0].event else {
            panic!("expected UserMessage");
        };
        assert!(images[0].data_base64.is_empty());
    }

    #[test]
    fn degrades_oversized_session_detail_queue_images() {
        use mesh_protocol::{PermissionMode, ProviderKind, QueuedMessage, Session, SessionStatus};
        let img = ImageAttachment {
            name: "q.png".into(),
            mime_type: "image/png".into(),
            data_base64: "B".repeat(4096),
        };
        let frame = ServerFrame::Response {
            id: 8,
            result: RpcResult::Ok(Box::new(Reply::SessionDetail {
                session: Box::new(Session {
                    id: "s1".into(),
                    title: "t".into(),
                    provider: ProviderKind::Mock,
                    model: "m".into(),
                    effort: None,
                    fast: false,
                    thinking: false,
                    context_tier: None,
                    agent_models: std::collections::BTreeMap::new(),
                    cwd: None,
                    permission: PermissionMode::Ask,
                    status: SessionStatus::Idle,
                    external_id: None,
                    parent_id: None,
                    archived: false,
                    unread: false,
                    pinned_at: None,
                    context_used: None,
                    context_limit: 0,
                    auto_compact_threshold: None,
                    process_alive: false,
                    pending_summary: None,
                    created_at: 1,
                    updated_at: 1,
                }),
                events: Vec::new(),
                has_more: false,
                queue: vec![QueuedMessage {
                    id: "q1".into(),
                    text: "hi".into(),
                    images: vec![img],
                    queued_at: 1,
                }],
                queue_held: false,
                pending_approvals: Vec::new(),
                pending_questions: Vec::new(),
                stats: None,
                collab: Vec::new(),
            })),
        };
        let bytes = fit_frame(frame, 1024, true).ok().flatten().unwrap();
        let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
        assert!(matches!(
            decoded,
            ServerFrame::Response {
                result: RpcResult::Ok(reply),
                ..
            } if matches!(reply.as_ref(), Reply::SessionDetail { queue, .. } if queue[0].images[0].data_base64.is_empty())
        ));
    }
}
