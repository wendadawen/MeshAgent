//! 同厂商断流限域续聊：仅在上一轮非用户打断失败（如连接中断、进程异常退出、建连失败）时，
//! 从本会话持久化事件流中提取最后一次成功/打断/切换之后的未确认请求与已执行工具结果，
//! 拼入本轮发送给底层驱动的输入中，不跨会话、不跨 Agent，也不落盘修改原始用户消息。

use mesh_protocol::{ErrorCode, Event, EventEnvelope, StreamChannel, TurnKind};

use crate::sessions::engine::Engine;

const MAX_SCAN_EVENTS: u32 = 256;
const MAX_RECOVERY_BYTES: usize = 32 * 1024;
const MAX_TOOL_OUTPUT_BYTES: usize = 2048;

pub(super) fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn truncate_to_chars(buf: &mut String, max_chars: usize) {
    if let Some((idx, _)) = buf.char_indices().nth(max_chars) {
        buf.truncate(idx);
    }
}

fn push_bounded(buf: &mut String, line: &str) {
    let remaining = MAX_RECOVERY_BYTES.saturating_sub(buf.len());
    if remaining == 0 {
        return;
    }
    if !buf.is_empty() && remaining > 1 {
        buf.push('\n');
    }
    let remaining = MAX_RECOVERY_BYTES.saturating_sub(buf.len());
    if remaining > 0 {
        buf.push_str(truncate_utf8(line, remaining));
    }
}

/// 若本会话在 `before_seq` 之前存在未确认的异常失败轮次，则拼出带断流续聊上下文的提示词；
/// 正常完成、用户主动打断或刚切换 Agent 后的新一轮直接原样返回 `latest_text`。
/// 所有落盘 `UserMessage` 的轮次（含系统唤醒）都必须走这里，否则先跑的唤醒轮会耗掉未完成请求的边界。
pub(super) async fn recover_disconnected_turn(
    engine: &Engine,
    session_id: &str,
    before_seq: u64,
    kind: TurnKind,
    latest_text: &str,
) -> String {
    let events = match engine
        .store
        .list_session_events_before(session_id, Some(before_seq), MAX_SCAN_EVENTS)
        .await
    {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!(session_id, "读取断流续聊历史失败，按原消息直接发送: {err}");
            return latest_text.to_owned();
        }
    };
    if events.is_empty() {
        return latest_text.to_owned();
    }

    let boundary = events.iter().rposition(|env| match &env.event {
        Event::AgentSwitched { .. }
        | Event::TurnFinished { ok: true, .. }
        | Event::TurnFinished {
            interrupted: true, ..
        } => true,
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            error,
            ..
        } => !error.as_ref().is_some_and(|err| {
            matches!(
                err.code,
                ErrorCode::AgentConnection
                    | ErrorCode::AgentExited
                    | ErrorCode::ProviderUnavailable
            )
        }),
        _ => false,
    });
    let tail = match boundary {
        Some(idx) => &events[idx + 1..],
        None => &events[..],
    };

    let has_disconnect = tail.iter().any(|env| {
        matches!(
            &env.event,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                error: Some(err),
                ..
            } if matches!(err.code, ErrorCode::AgentConnection | ErrorCode::AgentExited)
        )
    });
    let has_user_request = tail
        .iter()
        .any(|env| matches!(env.event, Event::UserMessage { .. }));
    if !has_disconnect || !has_user_request {
        return latest_text.to_owned();
    }

    let body = render_disconnected_tail(tail);
    if body.is_empty() {
        return latest_text.to_owned();
    }

    format!(
        "[本会话上一轮因连接或进程异常未完成，以下为仅限本会话的未确认请求与已产生记录；已完成操作请勿重复执行]\n{body}\n\n{}\n{latest_text}",
        latest_label(kind)
    )
}

/// 用户对话轮次沿用「用户最新消息」；系统唤醒等非用户来源使用中性标签，避免把唤醒文本冒充用户输入。
pub(super) fn latest_label(kind: TurnKind) -> &'static str {
    if kind == TurnKind::Chat {
        "[用户最新消息]"
    } else {
        "[本轮最新输入]"
    }
}

fn render_disconnected_tail(tail: &[EventEnvelope]) -> String {
    let mut body = String::new();
    let mut partial_reply = String::new();
    let mut partial_total_chars = 0usize;
    let flush_reply = |body: &mut String, reply: &mut String, total_chars: &mut usize| {
        let trimmed = reply.trim();
        if !trimmed.is_empty() {
            push_bounded(body, &format!("[已输出部分回复]\n{trimmed}"));
        }
        reply.clear();
        *total_chars = 0;
    };

    for env in tail {
        match &env.event {
            Event::TextDelta { text } => {
                partial_total_chars = partial_total_chars.saturating_add(text.chars().count());
                if partial_reply.len() < MAX_RECOVERY_BYTES / 2 {
                    let room = (MAX_RECOVERY_BYTES / 2).saturating_sub(partial_reply.len());
                    partial_reply.push_str(truncate_utf8(text, room));
                }
            }
            Event::StreamRollback {
                channel: StreamChannel::Text,
                chars,
            } => {
                let drop_chars = usize::try_from(*chars).unwrap_or(usize::MAX);
                partial_total_chars = partial_total_chars.saturating_sub(drop_chars);
                truncate_to_chars(&mut partial_reply, partial_total_chars);
            }
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                flush_reply(&mut body, &mut partial_reply, &mut partial_total_chars);
                if !text.trim().is_empty() {
                    push_bounded(&mut body, &format!("[用户未完成请求]\n{text}"));
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(&mut body, &mut partial_reply, &mut partial_total_chars);
                push_bounded(
                    &mut body,
                    &format!("[已调用工具] {name}: {}", truncate_utf8(input_summary, 256)),
                );
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(&mut body, &mut partial_reply, &mut partial_total_chars);
                let status = if *ok { "成功" } else { "失败" };
                let out = truncate_utf8(output_summary.trim(), MAX_TOOL_OUTPUT_BYTES);
                if !out.is_empty() {
                    push_bounded(&mut body, &format!("[已执行工具结果({status})]\n{out}"));
                }
            }
            _ => {}
        }
    }
    flush_reply(&mut body, &mut partial_reply, &mut partial_total_chars);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(seq: u64, event: Event) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: seq as i64 * 1000,
            session_id: Some("s1".into()),
            event,
        }
    }

    #[test]
    fn only_chat_turns_keep_the_user_label() {
        assert_eq!(latest_label(TurnKind::Chat), "[用户最新消息]");
        assert_eq!(latest_label(TurnKind::System), "[本轮最新输入]");
    }

    #[test]
    fn disconnected_tail_drops_rolled_back_draft_and_keeps_committed_and_retried_text() {
        let tail = vec![
            env(
                1,
                Event::UserMessage {
                    text: "查一下日志".into(),
                    images: vec![],
                },
            ),
            env(
                2,
                Event::TextDelta {
                    text: "先查一下。".into(),
                },
            ),
            env(
                3,
                Event::TextDelta {
                    text: "废稿⭐🚀".into(),
                },
            ),
            env(
                4,
                Event::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 4,
                },
            ),
            env(
                5,
                Event::TextDelta {
                    text: "重试正文".into(),
                },
            ),
        ];
        let rendered = render_disconnected_tail(&tail);
        assert!(rendered.contains("先查一下。重试正文"));
        assert!(!rendered.contains("废稿"));
    }
}
