//! 同厂商断流限域续聊与共用事件流摘要渲染：
//! 仅在上一轮非用户打断失败（如连接中断、进程异常退出）时提取未确认请求与已执行工具结果，
//! 并向 `handoff` 共享同一套有界 UTF-8 事件流摘要渲染实现。

use mesh_protocol::{ErrorCode, Event, EventEnvelope, ProviderKind, StreamChannel, TurnKind};

use crate::sessions::engine::Engine;

const MAX_SCAN_EVENTS: u32 = 256;
const MAX_RECOVERY_BYTES: usize = 32 * 1024;
const MAX_TOOL_INPUT_BYTES: usize = 256;
const MAX_TOOL_OUTPUT_BYTES: usize = 2048;

/// 事件流摘要渲染配置（断流续聊与跨 Agent 交接共享同一渲染引擎）。
#[derive(Debug, Clone, Copy)]
pub(super) struct SummaryRenderOptions {
    pub max_bytes: usize,
    pub max_tool_input_bytes: usize,
    pub max_tool_output_bytes: usize,
    pub reply_label: &'static str,
    pub user_label: &'static str,
    pub tool_call_label: &'static str,
    pub tool_result_label: &'static str,
    pub trim_user_text: bool,
}

/// 断流续聊提取结果：保留尾部正文以及边界处是否为跨 Agent 切换（用于首轮断流时保留交接上下文）。
pub(super) struct DisconnectedTail {
    pub section: String,
    pub switch_boundary: Option<(u64, ProviderKind)>,
}

pub(super) use crate::util::truncate_utf8;

fn truncate_to_chars(buf: &mut String, max_chars: usize) {
    if let Some((idx, _)) = buf.char_indices().nth(max_chars) {
        buf.truncate(idx);
    }
}

fn push_bounded(buf: &mut String, line: &str, max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(buf.len());
    if remaining == 0 {
        return;
    }
    if !buf.is_empty() && remaining > 1 {
        buf.push('\n');
    }
    let remaining = max_bytes.saturating_sub(buf.len());
    if remaining > 0 {
        buf.push_str(truncate_utf8(line, remaining));
    }
}

/// 将一段持久化事件渲染为有界 UTF-8 简洁摘要（正确处理 `StreamRollback` 草稿撤回）。
pub(super) fn render_event_summary<'a>(
    events: impl IntoIterator<Item = &'a EventEnvelope>,
    opts: SummaryRenderOptions,
) -> String {
    let mut body = String::new();
    let mut reply = String::new();
    let mut reply_chars = 0usize;
    let reply_cap = opts.max_bytes / 2;
    let flush_reply = |body: &mut String, reply: &mut String, chars: &mut usize| {
        let trimmed = reply.trim();
        if !trimmed.is_empty() {
            push_bounded(
                body,
                &format!("{}\n{trimmed}", opts.reply_label),
                opts.max_bytes,
            );
        }
        reply.clear();
        *chars = 0;
    };

    for env in events {
        match &env.event {
            Event::TextDelta { text } => {
                reply_chars = reply_chars.saturating_add(text.chars().count());
                if reply.len() < reply_cap {
                    let room = reply_cap.saturating_sub(reply.len());
                    reply.push_str(truncate_utf8(text, room));
                }
            }
            Event::StreamRollback {
                channel: StreamChannel::Text,
                chars,
            } => {
                let drop_chars = usize::try_from(*chars).unwrap_or(usize::MAX);
                reply_chars = reply_chars.saturating_sub(drop_chars);
                truncate_to_chars(&mut reply, reply_chars);
            }
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                let shown = if opts.trim_user_text {
                    text.trim()
                } else {
                    text.as_str()
                };
                if !text.trim().is_empty() {
                    push_bounded(
                        &mut body,
                        &format!("{}\n{shown}", opts.user_label),
                        opts.max_bytes,
                    );
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                let input = if opts.trim_user_text {
                    input_summary.trim()
                } else {
                    input_summary.as_str()
                };
                push_bounded(
                    &mut body,
                    &format!(
                        "{} {name}: {}",
                        opts.tool_call_label,
                        truncate_utf8(input, opts.max_tool_input_bytes)
                    ),
                    opts.max_bytes,
                );
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(&mut body, &mut reply, &mut reply_chars);
                let status = if *ok { "成功" } else { "失败" };
                let out = truncate_utf8(output_summary.trim(), opts.max_tool_output_bytes);
                if !out.is_empty() {
                    push_bounded(
                        &mut body,
                        &format!("{}({status})]\n{out}", opts.tool_result_label),
                        opts.max_bytes,
                    );
                }
            }
            _ => {}
        }
    }
    flush_reply(&mut body, &mut reply, &mut reply_chars);
    body
}

fn is_disconnect_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::AgentConnection | ErrorCode::AgentExited | ErrorCode::ProviderUnavailable
    )
}

/// 提取本会话在 `before_seq` 之前未确认的断流尾部段落（不含 `[用户最新消息]`）。
pub(super) async fn recover_disconnected_tail(
    engine: &Engine,
    session_id: &str,
    before_seq: u64,
) -> Option<DisconnectedTail> {
    let events = match engine
        .store
        .history_candidates(session_id, Some(before_seq), MAX_SCAN_EVENTS)
        .await
    {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!(session_id, "读取断流续聊历史失败，按原消息直接发送: {err}");
            return None;
        }
    };
    if events.is_empty() {
        return None;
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
        } => !error
            .as_ref()
            .is_some_and(|err| is_disconnect_error(err.code)),
        _ => false,
    });
    let switch_boundary = boundary.and_then(|idx| match &events[idx].event {
        Event::AgentSwitched { to_provider, .. } => Some((events[idx].seq, *to_provider)),
        _ => None,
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
            } if is_disconnect_error(err.code)
        )
    });
    let has_user_request = tail
        .iter()
        .any(|env| matches!(env.event, Event::UserMessage { .. }));
    if !has_disconnect || !has_user_request {
        return None;
    }

    let body = render_disconnected_tail(tail);
    if body.is_empty() {
        return None;
    }

    Some(DisconnectedTail {
        section: format!(
            "[本会话上一轮因连接或进程异常未完成，以下为仅限本会话的未确认请求与已产生记录；已完成操作请勿重复执行]\n{body}"
        ),
        switch_boundary,
    })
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
    render_event_summary(
        tail,
        SummaryRenderOptions {
            max_bytes: MAX_RECOVERY_BYTES,
            max_tool_input_bytes: MAX_TOOL_INPUT_BYTES,
            max_tool_output_bytes: MAX_TOOL_OUTPUT_BYTES,
            reply_label: "[已输出部分回复]",
            user_label: "[用户未完成请求]",
            tool_call_label: "[已调用工具]",
            tool_result_label: "[已执行工具结果",
            trim_user_text: false,
        },
    )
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
    fn disconnect_error_codes_include_provider_unavailable() {
        assert!(is_disconnect_error(ErrorCode::AgentConnection));
        assert!(is_disconnect_error(ErrorCode::AgentExited));
        assert!(is_disconnect_error(ErrorCode::ProviderUnavailable));
        assert!(!is_disconnect_error(ErrorCode::TurnFailed));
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
