//! 同厂商断流限域续聊：仅在上一轮非用户打断失败（如连接中断、进程异常退出、建连失败）时，
//! 从本会话持久化事件流中提取最后一次成功/打断/切换之后的未确认请求与已执行工具结果，
//! 拼入本轮发送给底层驱动的输入中，不跨会话、不跨 Agent，也不落盘修改原始用户消息。

use mesh_protocol::{ErrorCode, Event};

use crate::sessions::engine::Engine;

const MAX_SCAN_EVENTS: u32 = 256;
const MAX_RECOVERY_BYTES: usize = 32 * 1024;
const MAX_TOOL_OUTPUT_BYTES: usize = 2048;

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
pub(super) async fn recover_disconnected_turn(
    engine: &Engine,
    session_id: &str,
    before_seq: u64,
    latest_text: &str,
) -> String {
    let Ok(events) = engine
        .store
        .list_session_events_before(session_id, Some(before_seq), MAX_SCAN_EVENTS)
        .await
    else {
        return latest_text.to_owned();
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

    let mut body = String::new();
    let mut partial_reply = String::new();
    let flush_reply = |body: &mut String, reply: &mut String| {
        let trimmed = reply.trim();
        if !trimmed.is_empty() {
            push_bounded(body, &format!("[已输出部分回复]\n{trimmed}"));
        }
        reply.clear();
    };

    for env in tail {
        match &env.event {
            Event::TextDelta { text } => {
                if partial_reply.len() < MAX_RECOVERY_BYTES / 2 {
                    let room = (MAX_RECOVERY_BYTES / 2).saturating_sub(partial_reply.len());
                    partial_reply.push_str(truncate_utf8(text, room));
                }
            }
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                flush_reply(&mut body, &mut partial_reply);
                if !text.trim().is_empty() {
                    push_bounded(&mut body, &format!("[用户未完成请求]\n{text}"));
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(&mut body, &mut partial_reply);
                push_bounded(
                    &mut body,
                    &format!("[已调用工具] {name}: {}", truncate_utf8(input_summary, 256)),
                );
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(&mut body, &mut partial_reply);
                let status = if *ok { "成功" } else { "失败" };
                let out = truncate_utf8(output_summary.trim(), MAX_TOOL_OUTPUT_BYTES);
                if !out.is_empty() {
                    push_bounded(&mut body, &format!("[已执行工具结果({status})]\n{out}"));
                }
            }
            _ => {}
        }
    }
    flush_reply(&mut body, &mut partial_reply);

    if body.is_empty() {
        return latest_text.to_owned();
    }

    format!(
        "[本会话上一轮因连接或进程异常未完成，以下为仅限本会话的未确认请求与已产生记录；已完成操作请勿重复执行]\n{body}\n\n[用户最新消息]\n{latest_text}"
    )
}
