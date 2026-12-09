//! T3 Code 风格的分级预算交接渲染器：
//!
//! - 严格控制单条交接消息 UTF-8 字节数 ≤ 140 KB，杜绝触碰 `agy` 192 KB 单条静默截断墙；
//! - 优先 100% 完整保留所有轮次的对话正文（用户消息、助手回复、提问与回答）；
//! - 仅当原始工具 stdout 撑爆单条预算时分级精简早期轮次的超长工具输出，并同步落盘原始日志供新 Agent 按需读取；
//! - 永远锁死 `[用户最新消息]` 的安全预算，杜绝最新提问被截断导致答非所问。

use std::fmt::Write as _;

use mesh_protocol::{Event, EventEnvelope};

/// 单条交接上下文预算上限（UTF-8 字节），为 `[用户最新消息]` 与 CLI 包装留足 > 50 KB 余量（`agy` 单条硬截断为 192,000 字节）。
pub(super) const HANDOFF_MAX_BYTES: usize = 140_000;
/// 交接上下文 + `[用户最新消息]` 合并后的单条绝对护栏（UTF-8 字节）。
pub(super) const COMBINED_MAX_BYTES: usize = 175_000;

#[derive(Debug, Clone)]
pub(super) struct RenderedHandoff {
    pub inline: String,
    pub full_raw: Option<String>,
}

#[derive(Clone, Copy)]
enum ToolBudget {
    Full,
    Tier1 {
        recent_turns: usize,
        recent_cap: usize,
        older_cap: usize,
    },
    Tier2 {
        recent_turns: usize,
        recent_cap: usize,
        older_cmd_cap: usize,
    },
}

/// 按 T3 Code 分级预算渲染自最近一次 `/clear` 后的会话历史。
pub(super) fn render_budgeted_transcript(events: &[EventEnvelope]) -> RenderedHandoff {
    let start = events
        .iter()
        .rposition(|e| matches!(e.event, Event::SessionCleared))
        .map_or(0, |idx| idx + 1);
    let turns = split_turns(&events[start..]);
    if turns.is_empty() {
        return RenderedHandoff {
            inline: String::new(),
            full_raw: None,
        };
    }

    let full = render_turns(&turns, ToolBudget::Full);
    if full.trim().is_empty() {
        return RenderedHandoff {
            inline: String::new(),
            full_raw: None,
        };
    }
    if full.len() <= HANDOFF_MAX_BYTES {
        return RenderedHandoff {
            inline: full,
            full_raw: None,
        };
    }

    // Tier 1：100% 保留全部对话正文，最近 3 轮工具输出保留 4000 字，更早轮次巨型工具输出缩成首尾摘要。
    let tier1 = render_turns(
        &turns,
        ToolBudget::Tier1 {
            recent_turns: 3,
            recent_cap: 4_000,
            older_cap: 400,
        },
    );
    if tier1.len() <= HANDOFF_MAX_BYTES {
        return RenderedHandoff {
            inline: tier1,
            full_raw: Some(full),
        };
    }

    // Tier 2：100% 保留全部对话正文，最近 2 轮工具输出保留 1200 字，更早轮次仅保留工具名/命令/成败。
    let tier2 = render_turns(
        &turns,
        ToolBudget::Tier2 {
            recent_turns: 2,
            recent_cap: 1_200,
            older_cmd_cap: 120,
        },
    );
    if tier2.len() <= HANDOFF_MAX_BYTES {
        return RenderedHandoff {
            inline: tier2,
            full_raw: Some(full),
        };
    }

    // Tier 3：极端超长纯对话（数百轮）时保留首轮原始诉求 + 尽可能多的最近完整轮次，严格不超过单条字节上限。
    let tier3 = render_head_and_recent_turns(
        &turns,
        ToolBudget::Tier2 {
            recent_turns: 2,
            recent_cap: 800,
            older_cmd_cap: 80,
        },
        HANDOFF_MAX_BYTES,
    );
    RenderedHandoff {
        inline: tier3,
        full_raw: Some(full),
    }
}

/// 合并交接上下文与用户最新消息，确保 `[用户最新消息]` 永远 100% 完整且总字节数不超过单条安全护栏。
pub(super) fn wrap_safe_handoff(handoff: &str, user_text: &str) -> String {
    let suffix = format!("\n\n[用户最新消息]\n{user_text}");
    if handoff.len() + suffix.len() <= COMBINED_MAX_BYTES {
        return format!("{handoff}{suffix}");
    }
    let allowed = COMBINED_MAX_BYTES.saturating_sub(suffix.len() + 64);
    if allowed == 0 {
        return format!("[用户最新消息]\n{user_text}");
    }
    let kept_tail = tail_utf8_bytes(handoff, allowed);
    format!("[较早交接上下文已按单条上限裁剪]\n{kept_tail}{suffix}")
}

fn split_turns(events: &[EventEnvelope]) -> Vec<&[EventEnvelope]> {
    let mut turns = Vec::new();
    let mut start = 0usize;
    for (idx, env) in events.iter().enumerate() {
        if matches!(env.event, Event::UserMessage { .. }) && idx > start {
            turns.push(&events[start..idx]);
            start = idx;
        }
    }
    if start < events.len() {
        turns.push(&events[start..]);
    }
    turns
}

fn render_turns(turns: &[&[EventEnvelope]], budget: ToolBudget) -> String {
    let total = turns.len();
    let mut out = String::new();
    for (idx, turn) in turns.iter().enumerate() {
        let from_end = total.saturating_sub(1).saturating_sub(idx);
        let chunk = render_single_turn(turn, from_end, budget);
        out.push_str(&chunk);
    }
    out
}

fn render_head_and_recent_turns(
    turns: &[&[EventEnvelope]],
    budget: ToolBudget,
    max_bytes: usize,
) -> String {
    let total = turns.len();
    let rendered: Vec<String> = turns
        .iter()
        .enumerate()
        .map(|(idx, turn)| {
            let from_end = total.saturating_sub(1).saturating_sub(idx);
            render_single_turn(turn, from_end, budget)
        })
        .collect();
    if rendered.is_empty() {
        return String::new();
    }
    if rendered.len() == 1 {
        return tail_utf8_bytes(&rendered[0], max_bytes).to_owned();
    }

    let first_cap = max_bytes / 4;
    let first = if rendered[0].len() <= first_cap {
        rendered[0].clone()
    } else {
        format!(
            "{}\n…（首轮较长已截断）\n\n",
            head_utf8_bytes(&rendered[0], first_cap)
        )
    };
    let mut tail_parts: Vec<&str> = Vec::new();
    let mut used = first.len() + 128;
    let mut kept_tail_count = 0usize;
    for item in rendered[1..].iter().rev() {
        if used + item.len() > max_bytes && kept_tail_count > 0 {
            break;
        }
        used += item.len();
        tail_parts.push(item.as_str());
        kept_tail_count += 1;
    }
    tail_parts.reverse();
    let omitted = rendered
        .len()
        .saturating_sub(1)
        .saturating_sub(kept_tail_count);
    let mut out = String::with_capacity(max_bytes.min(used + 128));
    out.push_str(&first);
    if omitted > 0 {
        let _ = writeln!(
            out,
            "---（中间省略了 {omitted} 轮较早对话，完整原始记录见下方归档文件）---\n"
        );
    }
    for part in tail_parts {
        out.push_str(part);
    }
    if out.len() > max_bytes {
        tail_utf8_bytes(&out, max_bytes).to_owned()
    } else {
        out
    }
}

fn render_single_turn(events: &[EventEnvelope], from_end: usize, budget: ToolBudget) -> String {
    let mut out = String::new();
    let mut assistant_buf = String::new();

    let flush_assistant = |buf: &mut String, out: &mut String| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            let _ = writeln!(out, "### 助手\n{trimmed}\n");
        }
        buf.clear();
    };

    for env in events {
        match &env.event {
            Event::UserMessage { text, images } => {
                flush_assistant(&mut assistant_buf, &mut out);
                if images.is_empty() {
                    let _ = writeln!(out, "### 用户\n{}\n", text.trim());
                } else {
                    let names: Vec<&str> = images
                        .iter()
                        .map(|img| img.name.trim())
                        .filter(|n| !n.is_empty())
                        .collect();
                    let note = if names.is_empty() {
                        format!("（附带 {} 张图片）", images.len())
                    } else {
                        format!("（附带 {} 张图片：{}）", images.len(), names.join("、"))
                    };
                    let _ = writeln!(out, "### 用户\n{}\n{note}\n", text.trim());
                }
            }
            Event::TextDelta { text } => assistant_buf.push_str(text),
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let body = format_tool_input(input_summary, from_end, budget);
                let _ = writeln!(out, "- 调用工具 `{name}`: {body}");
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let status = if *ok { "成功" } else { "失败" };
                match format_tool_output(output_summary, from_end, budget) {
                    Some(body) => {
                        let _ = writeln!(out, "- 工具结果（{status}）: {body}\n");
                    }
                    None => {
                        let _ = writeln!(out, "- 工具结果（{status}，原始输出已归档）\n");
                    }
                }
            }
            Event::ApprovalResolved { decision, .. } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let label = match decision {
                    mesh_protocol::ApprovalDecision::Allow => "已批准",
                    mesh_protocol::ApprovalDecision::Deny => "已拒绝",
                };
                let _ = writeln!(out, "- 工具审批决策：{label}\n");
            }
            Event::QuestionRequested { request } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let _ = writeln!(out, "- 助手提问：{}", request.prompt);
            }
            Event::QuestionResolved { answer, .. } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let _ = writeln!(out, "- 用户回答：{answer}\n");
            }
            Event::TurnFinished { .. } => flush_assistant(&mut assistant_buf, &mut out),
            _ => {}
        }
    }
    flush_assistant(&mut assistant_buf, &mut out);
    out
}

fn format_tool_input(text: &str, from_end: usize, budget: ToolBudget) -> String {
    match budget {
        ToolBudget::Full => text.to_owned(),
        ToolBudget::Tier1 {
            recent_turns,
            recent_cap,
            older_cap,
        } => {
            let cap = if from_end < recent_turns {
                recent_cap
            } else {
                older_cap
            };
            head_tail_chars(text, cap)
        }
        ToolBudget::Tier2 {
            recent_turns,
            recent_cap,
            older_cmd_cap,
        } => {
            let cap = if from_end < recent_turns {
                recent_cap
            } else {
                older_cmd_cap
            };
            head_tail_chars(text, cap)
        }
    }
}

fn format_tool_output(text: &str, from_end: usize, budget: ToolBudget) -> Option<String> {
    match budget {
        ToolBudget::Full => Some(text.to_owned()),
        ToolBudget::Tier1 {
            recent_turns,
            recent_cap,
            older_cap,
        } => {
            let cap = if from_end < recent_turns {
                recent_cap
            } else {
                older_cap
            };
            Some(head_tail_chars(text, cap))
        }
        ToolBudget::Tier2 {
            recent_turns,
            recent_cap,
            ..
        } => {
            if from_end < recent_turns {
                Some(head_tail_chars(text, recent_cap))
            } else {
                None
            }
        }
    }
}

fn head_tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars || max_chars < 32 {
        return text.to_owned();
    }
    let head_len = max_chars * 2 / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total.saturating_sub(tail_len)).collect();
    let omitted = total.saturating_sub(head_len + tail_len);
    format!("{head}\n…（已省略 {omitted} 字，原文已归档）…\n{tail}")
}

fn head_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn tail_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(seq: u64, event: Event) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: Some("s1".into()),
            event,
        }
    }

    #[test]
    fn preserves_all_23_dialogue_turns_under_budget_when_tools_are_huge() {
        let mut events = Vec::new();
        let mut seq = 1u64;
        for turn in 1..=23 {
            events.push(env(
                seq,
                Event::UserMessage {
                    text: format!("第 {turn} 轮用户真实问题：安装算子包步骤 {turn}"),
                    images: Vec::new(),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                Event::ToolStarted {
                    call_id: format!("c{turn}"),
                    name: "shell".into(),
                    input_summary: format!("cat huge_skill_{turn}.md"),
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                Event::ToolFinished {
                    call_id: format!("c{turn}"),
                    ok: true,
                    output_summary: "巨型工具日志内容".repeat(2500),
                    input_summary: None,
                },
            ));
            seq += 1;
            events.push(env(
                seq,
                Event::TextDelta {
                    text: format!("第 {turn} 轮助手完整回复结论 {turn}"),
                },
            ));
            seq += 1;
        }

        let res = render_budgeted_transcript(&events);
        assert!(res.full_raw.is_some());
        assert!(
            res.inline.len() <= HANDOFF_MAX_BYTES,
            "inline bytes {} exceeded budget {}",
            res.inline.len(),
            HANDOFF_MAX_BYTES
        );
        for turn in 1..=23 {
            assert!(res.inline.contains(&format!("第 {turn} 轮用户真实问题")));
            assert!(
                res.inline
                    .contains(&format!("第 {turn} 轮助手完整回复结论"))
            );
        }

        let wrapped = wrap_safe_handoff(&res.inline, "你怎么搞的这么复杂？不能直接安装吗？");
        assert!(wrapped.len() <= COMBINED_MAX_BYTES);
        assert!(wrapped.ends_with("你怎么搞的这么复杂？不能直接安装吗？"));
    }

    #[test]
    fn short_session_transfers_verbatim_without_compaction() {
        let events = vec![
            env(
                1,
                Event::UserMessage {
                    text: "帮我看下 Cargo.toml".into(),
                    images: Vec::new(),
                },
            ),
            env(
                2,
                Event::ToolFinished {
                    call_id: "c1".into(),
                    ok: true,
                    output_summary: "version = 0.5.6".into(),
                    input_summary: None,
                },
            ),
            env(
                3,
                Event::TextDelta {
                    text: "已确认版本号".into(),
                },
            ),
        ];
        let res = render_budgeted_transcript(&events);
        assert!(res.full_raw.is_none());
        assert!(res.inline.contains("version = 0.5.6"));
        assert!(res.inline.contains("已确认版本号"));
    }
}
