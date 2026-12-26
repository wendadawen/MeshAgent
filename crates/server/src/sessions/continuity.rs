//! 同厂商断流限域续聊与共用事件流摘要渲染：
//! 仅在上一轮非用户打断失败（如连接中断、进程异常退出）时提取未确认请求与已执行工具结果，
//! 并向 `handoff` 共享同一套尾部优先、有界 UTF-8 事件流摘要渲染实现。

use mesh_protocol::{ErrorCode, Event, EventEnvelope, ProviderKind, StreamChannel, TurnKind};

use crate::sessions::engine::Engine;

const MAX_SCAN_EVENTS: u32 = 256;
const MAX_RECOVERY_BYTES: usize = 32 * 1024;
const MAX_TOOL_INPUT_BYTES: usize = 256;
const MAX_TOOL_OUTPUT_BYTES: usize = 2048;

/// 摘要渲染所需的正文与工具事件白名单（在 SQLite 层跳过 `thinking_delta`/`session_updated` 等高频非正文事件）。
pub(super) const SUMMARY_EVENT_TYPES: &[&str] = &[
    "user_message",
    "user_steered",
    "text_delta",
    "stream_rollback",
    "tool_started",
    "tool_finished",
];

/// 断流续聊扫描事件白名单：正文与工具事件加上边界事件。
const RECOVERY_EVENT_TYPES: &[&str] = &[
    "user_message",
    "user_steered",
    "text_delta",
    "stream_rollback",
    "tool_started",
    "tool_finished",
    "agent_switched",
    "turn_finished",
];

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

/// 断流续聊提取结果：保留尾部正文、切换边界以及覆盖起始序号（用于交接防重复）。
pub(super) struct DisconnectedTail {
    pub section: String,
    pub switch_boundary: Option<(u64, ProviderKind)>,
    pub start_seq: u64,
}

use crate::util::{truncate_utf8, truncate_utf8_tail};

fn truncate_to_chars(buf: &mut String, max_chars: usize) {
    if let Some((idx, _)) = buf.char_indices().nth(max_chars) {
        buf.truncate(idx);
    }
}

fn truncate_block_tail(block: &str, max_bytes: usize) -> String {
    if block.len() <= max_bytes {
        return block.to_owned();
    }
    if let Some(nl) = block.find('\n') {
        let prefix_len = nl + 1;
        if prefix_len < max_bytes {
            let (tail, _) = truncate_utf8_tail(&block[prefix_len..], max_bytes - prefix_len);
            if !tail.is_empty() {
                return format!("{}{tail}", &block[..prefix_len]);
            }
        }
    }
    truncate_utf8(block, max_bytes).to_owned()
}

/// 尾部优先拼装摘要块：最新轮次与最新工具结果保底，按时间顺序输出，且杜绝 `remaining == 1` 粘字符边界。
fn join_tail_bounded(blocks: Vec<String>, max_bytes: usize) -> String {
    if blocks.is_empty() || max_bytes == 0 {
        return String::new();
    }
    let mut selected: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    for block in blocks.into_iter().rev() {
        if block.is_empty() {
            continue;
        }
        let sep = usize::from(!selected.is_empty());
        let remaining = max_bytes.saturating_sub(used_bytes);
        if remaining <= sep {
            break;
        }
        let avail = remaining - sep;
        if block.len() <= avail {
            used_bytes += sep + block.len();
            selected.push(block);
        } else if selected.is_empty() {
            let trimmed = truncate_block_tail(&block, avail);
            if !trimmed.is_empty() {
                selected.push(trimmed);
            }
            break;
        } else {
            break;
        }
    }
    selected.reverse();
    selected.join("\n")
}

/// 将一段持久化事件渲染为尾部优先的有界 UTF-8 简洁摘要（正确处理 `StreamRollback` 草稿撤回）。
pub(super) fn render_event_summary<'a>(
    events: impl IntoIterator<Item = &'a EventEnvelope>,
    opts: SummaryRenderOptions,
) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut reply = String::new();
    let mut reply_chars = 0usize;
    let reply_cap = opts.max_bytes.max(1);
    let flush_reply = |blocks: &mut Vec<String>, reply: &mut String, chars: &mut usize| {
        let trimmed = reply.trim();
        if !trimmed.is_empty() {
            let (tail, _) = truncate_utf8_tail(trimmed, reply_cap);
            if !tail.is_empty() {
                blocks.push(format!("{}\n{tail}", opts.reply_label));
            }
        }
        reply.clear();
        *chars = 0;
    };

    for env in events {
        match &env.event {
            Event::TextDelta { text } => {
                reply_chars = reply_chars.saturating_add(text.chars().count());
                reply.push_str(text);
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
                flush_reply(&mut blocks, &mut reply, &mut reply_chars);
                let shown = if opts.trim_user_text {
                    text.trim()
                } else {
                    text.as_str()
                };
                if !text.trim().is_empty() {
                    blocks.push(format!("{}\n{shown}", opts.user_label));
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(&mut blocks, &mut reply, &mut reply_chars);
                let input = if opts.trim_user_text {
                    input_summary.trim()
                } else {
                    input_summary.as_str()
                };
                blocks.push(format!(
                    "{} {name}: {}",
                    opts.tool_call_label,
                    truncate_utf8(input, opts.max_tool_input_bytes)
                ));
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(&mut blocks, &mut reply, &mut reply_chars);
                let status = if *ok { "成功" } else { "失败" };
                let out = truncate_utf8(output_summary.trim(), opts.max_tool_output_bytes);
                if !out.is_empty() {
                    blocks.push(format!("{}({status})]\n{out}", opts.tool_result_label));
                }
            }
            _ => {}
        }
    }
    flush_reply(&mut blocks, &mut reply, &mut reply_chars);
    join_tail_bounded(blocks, opts.max_bytes)
}

fn is_disconnect_error(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::AgentConnection | ErrorCode::AgentExited | ErrorCode::ProviderUnavailable
    )
}

/// 判定某条 `TurnFinished` 是否属于可断尾续聊的异常中断（网络/进程异常或 Hub 重启启动恢复）：
/// 用户主动打断（`interrupted: true, error: None`）不视为断流，仍作为断尾续聊的硬边界。
fn is_disconnect_turn_finish(event: &Event) -> bool {
    match event {
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            error: Some(err),
            ..
        } => is_disconnect_error(err.code),
        Event::TurnFinished {
            turn_id,
            ok: false,
            interrupted: true,
            error: Some(err),
            ..
        } => turn_id.starts_with("recovered-") && is_disconnect_error(err.code),
        _ => false,
    }
}

/// 提取本会话在 `before_seq` 之前未确认的断流尾部段落（不含 `[用户最新消息]`）。
pub(super) async fn recover_disconnected_tail(
    engine: &Engine,
    session_id: &str,
    before_seq: u64,
) -> Option<DisconnectedTail> {
    if before_seq <= 1 {
        return None;
    }
    let mut events = match engine
        .store
        .list_session_events_range_by_types_desc(
            session_id,
            None,
            Some(before_seq - 1),
            RECOVERY_EVENT_TYPES,
            MAX_SCAN_EVENTS,
        )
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
    events.reverse();

    let boundary = events.iter().rposition(|env| match &env.event {
        Event::AgentSwitched { .. } | Event::TurnFinished { ok: true, .. } => true,
        ev @ Event::TurnFinished { .. } => !is_disconnect_turn_finish(ev),
        _ => false,
    });
    let switch_boundary = boundary.and_then(|idx| match &events[idx].event {
        Event::AgentSwitched { to_provider, .. } => Some((events[idx].seq, *to_provider)),
        _ => None,
    });
    let has_disconnect = {
        let tail = match boundary {
            Some(idx) => &events[idx + 1..],
            None => &events[..],
        };
        tail.iter().any(|env| is_disconnect_turn_finish(&env.event))
    };
    if !has_disconnect {
        return None;
    }

    let mut has_user_request = match boundary {
        Some(idx) => &events[idx + 1..],
        None => &events[..],
    }
    .iter()
    .any(|env| matches!(env.event, Event::UserMessage { .. }));

    // 长断流回合超过 256 事件窗口时，向上回查最近 1 条边界/用户消息补回轮首 UserMessage。
    if boundary.is_none()
        && !has_user_request
        && let Some(first_seq) = events.first().map(|env| env.seq)
        && first_seq > 1
    {
        match engine
            .store
            .list_session_events_range_by_types_desc(
                session_id,
                None,
                Some(first_seq - 1),
                &["user_message", "turn_finished", "agent_switched"],
                1,
            )
            .await
        {
            Ok(prev) => {
                if let Some(env) = prev.into_iter().next()
                    && matches!(env.event, Event::UserMessage { .. })
                {
                    events.insert(0, env);
                    has_user_request = true;
                }
            }
            Err(err) => {
                tracing::warn!(session_id, "回查断流轮首用户消息失败，跳过续聊摘要: {err}");
                return None;
            }
        }
    }
    if !has_user_request {
        return None;
    }

    let tail = match boundary {
        Some(idx) => &events[idx + 1..],
        None => &events[..],
    };
    let body = render_disconnected_tail(tail);
    if body.is_empty() {
        return None;
    }
    let start_seq = tail.first().map_or(before_seq, |env| env.seq);

    Some(DisconnectedTail {
        section: format!(
            "[本会话上一轮因连接或进程异常未完成，以下为仅限本会话的未确认请求与已产生记录；已完成操作请勿重复执行]\n{body}"
        ),
        switch_boundary,
        start_seq,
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

    #[test]
    fn tail_first_summary_preserves_newest_turn_and_never_glues_at_one_byte_remaining() {
        let events = vec![
            env(
                1,
                Event::UserMessage {
                    text: "OLD-TURN-".repeat(20),
                    images: vec![],
                },
            ),
            env(
                2,
                Event::ToolFinished {
                    call_id: "t1".into(),
                    ok: true,
                    output_summary: "LATEST-TOOL-OK".into(),
                    input_summary: None,
                },
            ),
            env(
                3,
                Event::TextDelta {
                    text: "NEWEST-REPLY".into(),
                },
            ),
        ];
        let rendered = render_event_summary(
            &events,
            SummaryRenderOptions {
                max_bytes: 96,
                max_tool_input_bytes: 64,
                max_tool_output_bytes: 64,
                reply_label: "[助手回复]",
                user_label: "[用户消息]",
                tool_call_label: "[调用工具]",
                tool_result_label: "[工具结果",
                trim_user_text: true,
            },
        );
        assert!(rendered.len() <= 96);
        assert!(rendered.contains("LATEST-TOOL-OK"));
        assert!(rendered.contains("NEWEST-REPLY"));
        assert!(!rendered.contains("OLD-TURN-"));

        // remaining == 1 边界绝不省略换行直接粘字符。
        let glued = join_tail_bounded(vec!["older".into(), "abc".into()], 4);
        assert_eq!(glued, "abc");
    }

    #[test]
    fn long_reply_preserves_tail_conclusion_and_applies_late_rollback() {
        let head = "A".repeat(26 * 1024);
        let tail_conclusion = format!("{}FINAL-CONCLUSION-4K", "结".repeat(1400));
        let events = vec![
            env(1, Event::TextDelta { text: head }),
            env(
                2,
                Event::TextDelta {
                    text: tail_conclusion.clone(),
                },
            ),
            env(
                3,
                Event::TextDelta {
                    text: "废稿尾部".into(),
                },
            ),
            env(
                4,
                Event::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 4,
                },
            ),
        ];
        let rendered = render_event_summary(
            &events,
            SummaryRenderOptions {
                max_bytes: 4096,
                max_tool_input_bytes: 256,
                max_tool_output_bytes: 1024,
                reply_label: "[助手回复]",
                user_label: "[用户消息]",
                tool_call_label: "[调用工具]",
                tool_result_label: "[工具结果",
                trim_user_text: true,
            },
        );
        assert!(rendered.len() <= 4096);
        assert!(rendered.starts_with("[助手回复]\n"));
        assert!(rendered.ends_with("FINAL-CONCLUSION-4K"));
        assert!(!rendered.contains("废稿尾部"));
        assert!(!rendered.contains("AAAA"));
    }
}
