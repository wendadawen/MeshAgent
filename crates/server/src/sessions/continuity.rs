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
    "turn_finished",
    "turn_retried",
    "user_message",
    "user_steered",
    "turn_started",
    "text_delta",
    "stream_rollback",
    "tool_started",
    "tool_finished",
];

/// 断流续聊扫描事件白名单：正文与工具事件加上边界事件。
const RECOVERY_EVENT_TYPES: &[&str] = &[
    "turn_retried",
    "user_message",
    "user_steered",
    "turn_started",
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
    const ELLIPSIS: &str = "…";
    if let Some(nl) = block.find('\n') {
        let prefix_len = nl + 1;
        if prefix_len + ELLIPSIS.len() < max_bytes {
            let (tail, _) = truncate_utf8_tail(
                &block[prefix_len..],
                max_bytes - prefix_len - ELLIPSIS.len(),
            );
            if !tail.is_empty() {
                return format!("{}{ELLIPSIS}{tail}", &block[..prefix_len]);
            }
        }
    }
    if max_bytes > ELLIPSIS.len() {
        let (tail, _) = truncate_utf8_tail(block, max_bytes - ELLIPSIS.len());
        if !tail.is_empty() {
            return format!("{ELLIPSIS}{tail}");
        }
    }
    truncate_utf8(block, max_bytes).to_owned()
}

/// 剥离历史续聊/交接前缀，防止连续强杀或回显触发 O(2^N) 指数膨胀。
fn strip_continuity_preamble(mut text: &str) -> &str {
    const HEADERS: &[&str] = &[
        "[本会话上一轮因连接或进程异常未完成",
        "[本会话已切换至当前 Agent",
        "[本会话已切回当前 Agent",
        "[本会话底层原生线程已重置",
    ];
    const SPLIT_MARKERS: &[&str] = &["\n[用户最新消息]\n", "\n[本轮最新输入]\n"];
    loop {
        let trimmed = text.trim_start();
        let has_header = HEADERS.iter().any(|h| trimmed.starts_with(h));
        if !has_header {
            break;
        }
        let next = SPLIT_MARKERS
            .iter()
            .filter_map(|m| trimmed.rfind(m).map(|pos| &trimmed[pos + m.len()..]))
            .max_by_key(|s| usize::MAX - s.len());
        match next {
            Some(rest) if rest.len() < text.len() => text = rest,
            _ => break,
        }
    }
    text
}

/// 清洗摘要文本：移除 NUL、ANSI 转义序列、控制字符（保留 `\n`/`\t`），并转义伪造段落边界标记。
fn sanitize_summary_text(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // 跳过 ANSI CSI (`\x1b[...<letter>`) 或 OSC (`\x1b]...(\x07|\x1b\\)`) 序列。
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            cleaned.push('\n');
            continue;
        }
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            cleaned.push(ch);
        }
    }
    const MARKER_PREFIXES: &[&str] = &[
        "[用户消息]",
        "[用户最新消息]",
        "[用户未完成请求]",
        "[助手回复]",
        "[已输出部分回复]",
        "[调用工具]",
        "[已调用工具]",
        "[工具结果",
        "[已执行工具结果",
        "[本轮最新输入]",
        "[本会话",
    ];
    let mut out = String::with_capacity(cleaned.len());
    for (idx, line) in cleaned.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let escaped_inline = line
            .replace("[用户最新消息]", "\\[用户最新消息]")
            .replace("[本轮最新输入]", "\\[本轮最新输入]");
        let trimmed = escaped_inline.trim_start();
        if MARKER_PREFIXES.iter().any(|p| trimmed.starts_with(p))
            && let Some(bracket) = escaped_inline.find('[')
        {
            out.push_str(&escaped_inline[..bracket]);
            out.push('\\');
            out.push_str(&escaped_inline[bracket..]);
        } else {
            out.push_str(&escaped_inline);
        }
    }
    out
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

/// 将一段持久化事件渲染为尾部优先的有界 UTF-8 简洁摘要（正确处理跨工具 `StreamRollback`、图片与标记转义）。
pub(super) fn render_event_summary<'a>(
    events: impl IntoIterator<Item = &'a EventEnvelope>,
    opts: SummaryRenderOptions,
) -> String {
    let mut blocks: Vec<String> = Vec::new();
    // 记录已刷入 blocks 的助手回复 `(block_idx, prefix_len, body_chars)`，支持跨 ToolStarted 的 StreamRollback。
    let mut flushed_replies: Vec<(usize, usize, usize)> = Vec::new();
    let mut reply = String::new();
    let mut reply_chars = 0usize;
    let reply_cap = opts.max_bytes.max(1);
    let reply_prefix_len = opts.reply_label.len() + 1;
    let flush_reply = |blocks: &mut Vec<String>,
                       flushed: &mut Vec<(usize, usize, usize)>,
                       reply: &mut String,
                       chars: &mut usize| {
        let stripped = strip_continuity_preamble(reply.trim());
        let cleaned = sanitize_summary_text(stripped);
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            let (tail, _) = truncate_utf8_tail(trimmed, reply_cap);
            if !tail.is_empty() {
                let body_chars = tail.chars().count();
                let idx = blocks.len();
                blocks.push(format!("{}\n{tail}", opts.reply_label));
                flushed.push((idx, reply_prefix_len, body_chars));
            }
        }
        reply.clear();
        *chars = 0;
    };

    for env in events {
        match &env.event {
            Event::TurnStarted { .. } => {
                flush_reply(
                    &mut blocks,
                    &mut flushed_replies,
                    &mut reply,
                    &mut reply_chars,
                );
                flushed_replies.clear();
            }
            Event::TextDelta { text } => {
                reply_chars = reply_chars.saturating_add(text.chars().count());
                reply.push_str(text);
            }
            Event::StreamRollback {
                channel: StreamChannel::Text,
                chars,
            } => {
                let mut drop_chars = usize::try_from(*chars).unwrap_or(usize::MAX);
                let drop_live = drop_chars.min(reply_chars);
                reply_chars = reply_chars.saturating_sub(drop_live);
                truncate_to_chars(&mut reply, reply_chars);
                drop_chars = drop_chars.saturating_sub(drop_live);
                // 若回滚跨过了已刷入 `blocks` 的助手草稿（如先 `ToolStarted` 再 `StreamRollback`），继续回退已刷入回复块。
                while drop_chars > 0 {
                    let Some((idx, prefix_len, body_chars)) = flushed_replies.pop() else {
                        break;
                    };
                    if drop_chars >= body_chars {
                        drop_chars -= body_chars;
                        blocks[idx].clear();
                    } else {
                        let keep = body_chars - drop_chars;
                        let mut body = blocks[idx][prefix_len..].to_owned();
                        truncate_to_chars(&mut body, keep);
                        blocks[idx].truncate(prefix_len);
                        blocks[idx].push_str(&body);
                        flushed_replies.push((idx, prefix_len, keep));
                        break;
                    }
                }
            }
            Event::UserMessage { text, images, .. } | Event::UserSteered { text, images, .. } => {
                flush_reply(
                    &mut blocks,
                    &mut flushed_replies,
                    &mut reply,
                    &mut reply_chars,
                );
                // 插话保留原文，同轮草稿仍可撤销。
                if matches!(env.event, Event::UserMessage { .. }) {
                    flushed_replies.clear();
                }
                let stripped = strip_continuity_preamble(text.as_str());
                let raw_shown = if opts.trim_user_text {
                    stripped.trim()
                } else {
                    stripped
                };
                let shown = sanitize_summary_text(raw_shown);
                let mut body = String::new();
                if !shown.trim().is_empty() {
                    body.push_str(&shown);
                }
                if !images.is_empty() {
                    let names: Vec<String> = images
                        .iter()
                        .map(|img| {
                            let name = sanitize_summary_text(img.name.trim());
                            if name.is_empty() {
                                "image".to_owned()
                            } else {
                                truncate_utf8(&name, 64).to_owned()
                            }
                        })
                        .collect();
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    body.push_str(&format!("[图片附件: {}]", names.join(", ")));
                }
                if !body.is_empty() {
                    blocks.push(format!("{}\n{body}", opts.user_label));
                }
            }
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_reply(
                    &mut blocks,
                    &mut flushed_replies,
                    &mut reply,
                    &mut reply_chars,
                );
                let input = if opts.trim_user_text {
                    input_summary.trim()
                } else {
                    input_summary.as_str()
                };
                let safe_name = sanitize_summary_text(name);
                let safe_input =
                    sanitize_summary_text(truncate_utf8(input, opts.max_tool_input_bytes));
                blocks.push(format!(
                    "{} {safe_name}: {safe_input}",
                    opts.tool_call_label
                ));
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_reply(
                    &mut blocks,
                    &mut flushed_replies,
                    &mut reply,
                    &mut reply_chars,
                );
                let status = if *ok { "成功" } else { "失败" };
                let out = sanitize_summary_text(truncate_utf8(
                    output_summary.trim(),
                    opts.max_tool_output_bytes,
                ));
                if !out.is_empty() {
                    blocks.push(format!("{}({status})]\n{out}", opts.tool_result_label));
                } else if !*ok {
                    blocks.push(format!(
                        "{}({status})]\n（无错误输出）",
                        opts.tool_result_label
                    ));
                }
            }
            _ => {}
        }
    }
    flush_reply(
        &mut blocks,
        &mut flushed_replies,
        &mut reply,
        &mut reply_chars,
    );
    join_tail_bounded(blocks, opts.max_bytes)
}

/// 倒序略过被明确重试的旧输入，保留模型输出、工具记录和独立发送的同文请求。
pub(super) fn collapse_retries(events: &mut Vec<EventEnvelope>) -> bool {
    let mut omitted = false;
    let mut retried = std::collections::HashSet::new();
    let mut omit = false;
    events.retain(|env| match &env.event {
        Event::TurnRetried { turn_id } => {
            retried.insert(turn_id.clone());
            false
        }
        Event::TurnFinished { turn_id, .. } => {
            omit = retried.contains(turn_id);
            true
        }
        Event::UserMessage { .. } => {
            omitted |= omit;
            !std::mem::take(&mut omit)
        }
        _ => true,
    });
    omitted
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
            error: Some(err),
            ..
        } => is_disconnect_error(err.code),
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
    let last = engine
        .store
        .summary_events_desc(
            session_id,
            None,
            Some(before_seq - 1),
            &["turn_finished", "agent_switched"],
            1,
        )
        .await
        .ok()?
        .pop()?;
    if !is_disconnect_turn_finish(&last.event) {
        return None;
    }
    let mut events = match engine
        .store
        .summary_events_desc(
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
    let retried = collapse_retries(&mut events);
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

    let mut has_user_request = retried
        || match boundary {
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
            .summary_events_desc(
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
#[path = "continuity_tests.rs"]
mod tests;
