//! 交接记录按 UTF-8 字节预算生成，用户要求优先，超额原文保存到归档。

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
    pub dialogue_preserved: bool,
}

#[derive(Clone, Copy)]
enum ToolBudget {
    Full,
    Dialogue,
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

fn since_clear(events: &[EventEnvelope]) -> &[EventEnvelope] {
    let start = events
        .iter()
        .rposition(|e| matches!(e.event, Event::SessionCleared))
        .map_or(0, |idx| idx + 1);
    &events[start..]
}

pub(super) fn render_full_transcript(events: &[EventEnvelope]) -> String {
    render_turns(&split_turns(since_clear(events)), ToolBudget::Full)
}

/// 首先缩减工具日志，优先保留用户要求与对话正文。
pub(super) fn render_budgeted_transcript(events: &[EventEnvelope]) -> RenderedHandoff {
    let turns = split_turns(since_clear(events));
    if turns.is_empty() {
        return RenderedHandoff {
            inline: String::new(),
            full_raw: None,
            dialogue_preserved: true,
        };
    }

    let full = render_turns(&turns, ToolBudget::Full);
    if full.trim().is_empty() {
        return RenderedHandoff {
            inline: String::new(),
            full_raw: None,
            dialogue_preserved: true,
        };
    }
    if full.len() <= HANDOFF_MAX_BYTES {
        return RenderedHandoff {
            inline: full,
            full_raw: None,
            dialogue_preserved: true,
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
            dialogue_preserved: true,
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
            dialogue_preserved: true,
        };
    }

    let dialogue = render_turns(&turns, ToolBudget::Dialogue);
    let dialogue_preserved = dialogue.len() <= HANDOFF_MAX_BYTES;
    RenderedHandoff {
        inline: if dialogue_preserved {
            dialogue
        } else {
            render_priority_history(&turns, HANDOFF_MAX_BYTES)
        },
        full_raw: Some(full),
        dialogue_preserved,
    }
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

/// 超长对话先放用户的原始要求和回答，再用余量保留最近回复。各段分别裁剪，
/// 永远不会因为最后一轮特别长而从整个交接文本的中间切起。
fn render_priority_history(turns: &[&[EventEnvelope]], budget: usize) -> String {
    let user_messages: Vec<_> = turns
        .iter()
        .flat_map(|turn| turn.iter())
        .filter_map(|env| match &env.event {
            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                Some(format!("### 用户\n{}\n\n", text.trim()))
            }
            Event::QuestionResolved { answer, .. } => {
                Some(format!("### 用户回答\n{}\n\n", answer.trim()))
            }
            _ => None,
        })
        .collect();
    let mut out = String::from("## 历史用户要求\n\n");
    let user_budget = budget.saturating_sub(out.len() + 128);
    let bytes: usize = user_messages.iter().map(String::len).sum();
    if bytes <= user_budget {
        for text in &user_messages {
            out.push_str(text);
        }
    } else if let Some((first, rest)) = user_messages.split_first() {
        let first = excerpt(first, user_budget / 4);
        let allowance = user_budget.saturating_sub(first.len());
        let mut available = allowance;
        let mut kept = Vec::new();
        for text in rest.iter().rev() {
            if kept.is_empty() {
                let last = excerpt(text, available);
                available -= last.len();
                kept.push(last);
            } else if text.len() <= available {
                available -= text.len();
                kept.push(text.clone());
            } else {
                break;
            }
        }
        out.push_str(&first);
        if kept.len() < rest.len() {
            let _ = writeln!(
                out,
                "\n中间 {} 条用户消息或回答见归档。\n",
                rest.len() - kept.len()
            );
        }
        for text in kept.into_iter().rev() {
            out.push_str(&text);
        }
    }

    let recent_header = "\n## 最近对话节选\n\n";
    let available = budget.saturating_sub(out.len() + recent_header.len());
    if available >= 1024
        && let Some(turn) = turns.last()
    {
        let latest = render_single_turn(turn, 0, ToolBudget::Dialogue);
        out.push_str(recent_header);
        out.push_str(&excerpt(&latest, available));
    }
    out
}

fn excerpt(text: &str, max_bytes: usize) -> String {
    const NOTE: &str = "\n…（此段节选，原文见归档）…\n";
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes <= NOTE.len() {
        return head_utf8_bytes(text, max_bytes).to_owned();
    }
    let room = max_bytes - NOTE.len();
    let head = head_utf8_bytes(text, room / 2);
    let tail = tail_utf8_bytes(text, room - head.len());
    format!("{head}{NOTE}{tail}")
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
            Event::UserMessage { text, images } | Event::UserSteered { text, images, .. } => {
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
                if matches!(budget, ToolBudget::Dialogue) {
                    continue;
                }
                flush_assistant(&mut assistant_buf, &mut out);
                let body = format_tool_input(input_summary, from_end, budget);
                let _ = writeln!(out, "- 调用工具 `{name}`: {body}");
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                if matches!(budget, ToolBudget::Dialogue) {
                    continue;
                }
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
            Event::TurnFinished {
                ok, interrupted, ..
            } => {
                flush_assistant(&mut assistant_buf, &mut out);
                if !ok {
                    let status = if *interrupted { "打断" } else { "失败" };
                    let _ = writeln!(out, "（此轮已{status}，上面的操作记录可能只有部分完成）\n");
                }
            }
            _ => {}
        }
    }
    flush_assistant(&mut assistant_buf, &mut out);
    out
}

fn format_tool_input(text: &str, from_end: usize, budget: ToolBudget) -> String {
    match budget {
        ToolBudget::Full => text.to_owned(),
        ToolBudget::Dialogue => String::new(),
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
        ToolBudget::Dialogue => None,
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

        assert!(res.dialogue_preserved);
    }

    #[test]
    fn giant_last_turn_preserves_all_user_instructions_and_writes_original_history() {
        let mut events = Vec::new();
        for seq in 1..=254 {
            events.push(env(
                seq,
                Event::UserMessage {
                    text: format!("用户历史要求第 {seq} 条。"),
                    images: Vec::new(),
                },
            ));
        }
        events.push(env(
            255,
            Event::ToolFinished {
                call_id: "giant".into(),
                ok: true,
                output_summary: "工具的输出".repeat(12_000),
                input_summary: None,
            },
        ));
        events.push(env(
            256,
            Event::TextDelta {
                text: format!("任务最后回复：{}结尾保留。", "细节".repeat(36_000)),
            },
        ));
        let result = render_budgeted_transcript(&events);
        assert!(!result.dialogue_preserved);
        assert!(result.inline.len() <= HANDOFF_MAX_BYTES);
        assert!(result.inline.contains("用户历史要求第 1 条。"));
        assert!(result.inline.contains("用户历史要求第 128 条。"));
        assert!(result.inline.contains("用户历史要求第 254 条。"));
        assert!(result.inline.contains("结尾保留。"));
        assert!(
            result
                .full_raw
                .is_some_and(|raw| raw.contains("工具的输出"))
        );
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
