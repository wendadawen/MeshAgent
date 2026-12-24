//! 协作自动继续与子提问父唤醒提示词拼装（纯函数，严格守住单轮长度预算与轮次回执可见性）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::CollabTurnStatus;

use crate::sessions::{PendingCollabQuestion, PendingCollabTurn};
use crate::team::{TITLE_PREVIEW_CHARS, compact_inline};

/// 严格低于 `sessions/collab/wake.rs` 的 `MAX_COLLAB_CONTINUE_PROMPT_CHARS`（16_000），杜绝因截断吞掉未交付轮次。
const SAFE_CONTINUE_PROMPT_CHARS: usize = 15_500;
/// 拼入父唤醒提示前对单条子提问正文限长，给标题与末尾 `mesh_team_decide_request` 指令留足预算。
const QUESTION_PROMPT_MAX_CHARS: usize = 8_000;
const ERROR_PREVIEW_CHARS: usize = 80;

/// 生成单次合并协作续跑提示词及实际交付的明确 `turn_id` 列表；
/// 任何因长度受限暂未列入本批的轮次绝不放进回执列表，保持未处理等待后续投递。
pub(super) fn format_collab_continue_batch(pending: &[PendingCollabTurn]) -> (String, Vec<String>) {
    if pending.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut seen = HashSet::with_capacity(pending.len());
    let unique: Vec<&PendingCollabTurn> = pending
        .iter()
        .filter(|item| seen.insert(item.turn.turn_id.as_str()))
        .collect();
    let detailed = render_detailed(&unique);
    if detailed.chars().count() <= SAFE_CONTINUE_PROMPT_CHARS {
        let ids = unique.iter().map(|i| i.turn.turn_id.clone()).collect();
        return (detailed, ids);
    }
    render_grouped_batch(&unique, SAFE_CONTINUE_PROMPT_CHARS)
}

fn render_detailed(items: &[&PendingCollabTurn]) -> String {
    let mut out = format!(
        "[协作结果待处理] 共有 {} 轮未处理的协作已完成。请调用 `mesh_team_read_child(child_id, turn_id)` 读取对应轮次结果（如需总览可调 `mesh_team_list_children`）：\n",
        items.len()
    );
    for item in items {
        let title = compact_inline(&item.child_title, TITLE_PREVIEW_CHARS);
        let status = if item.turn.status == CollabTurnStatus::Error {
            "失败"
        } else {
            "完成"
        };
        out.push_str(&format!(
            "- child_id={} 标题「{}」 第{}轮 turn_id={} 状态={}",
            item.turn.child_id, title, item.turn.round, item.turn.turn_id, status
        ));
        if item.turn.status == CollabTurnStatus::Error
            && let Some(err) = item.turn.error.as_deref()
        {
            let short = compact_inline(err, ERROR_PREVIEW_CHARS);
            if !short.is_empty() {
                out.push_str(&format!(" 错误={short}"));
            }
        }
        out.push('\n');
    }
    out
}

fn render_grouped_batch(items: &[&PendingCollabTurn], max_chars: usize) -> (String, Vec<String>) {
    let mut order: Vec<&str> = Vec::new();
    let mut by_child: HashMap<&str, Vec<&PendingCollabTurn>> = HashMap::new();
    for &item in items {
        let cid = item.turn.child_id.as_str();
        if !by_child.contains_key(cid) {
            order.push(cid);
        }
        by_child.entry(cid).or_default().push(item);
    }
    let (total_children, total_turns) = (order.len(), items.len());
    let overhead = batch_header(total_children, total_turns, total_turns.saturating_sub(1))
        .chars()
        .count()
        + batch_footer(total_turns).chars().count()
        + 1;
    let body_budget = max_chars.saturating_sub(overhead);

    let (mut body, mut body_chars, mut delivered) = (String::new(), 0usize, Vec::new());
    'outer: for cid in &order {
        let Some(turns) = by_child.get(cid) else {
            continue;
        };
        let (prefix, suffix) = (format!("- child_id={cid} rounds=["), "]\n");
        let mut parts = Vec::new();
        let mut line_chars = prefix.chars().count() + suffix.chars().count();
        for item in turns {
            let tag = if item.turn.status == CollabTurnStatus::Error {
                "err"
            } else {
                "ok"
            };
            let part = format!("r{}:{}({})", item.turn.round, item.turn.turn_id, tag);
            let add = part.chars().count() + usize::from(!parts.is_empty());
            if body_chars + line_chars + add > body_budget {
                if !parts.is_empty() {
                    body.push_str(&format!("{prefix}{}{suffix}", parts.join(",")));
                }
                break 'outer;
            }
            parts.push(part);
            line_chars += add;
            delivered.push(item.turn.turn_id.clone());
        }
        if !parts.is_empty() {
            body.push_str(&format!("{prefix}{}{suffix}", parts.join(",")));
            body_chars += line_chars;
        }
    }
    if delivered.is_empty() {
        return (String::new(), Vec::new());
    }
    let rem = total_turns.saturating_sub(delivered.len());
    let header = batch_header(total_children, total_turns, delivered.len());
    (format!("{header}{body}{}", batch_footer(rem)), delivered)
}

fn batch_header(total_children: usize, total_turns: usize, delivered_turns: usize) -> String {
    if delivered_turns >= total_turns {
        format!(
            "[协作结果待处理] 共 {total_children} 项子会话、{total_turns} 轮未处理已完成。请调用 `mesh_team_read_child(child_id, turn_id)` 获取各轮结果：\n"
        )
    } else {
        format!(
            "[协作结果待处理] 共 {total_children} 项子会话、{total_turns} 轮未处理已完成；受长度限制本次先交付 {delivered_turns} 轮，请调用 `mesh_team_read_child(child_id, turn_id)` 获取以下各轮结果：\n"
        )
    }
}

/// 构造子会话提问的父唤醒提示：先对单条 `item.prompt` 保留换行限长，避免末尾工具调用与超时指令被 16k 上限截断。
pub(super) fn format_question_wake_prompt(
    item: &PendingCollabQuestion,
    timeout_secs: u64,
) -> String {
    let title = compact_inline(&item.child_title, TITLE_PREVIEW_CHARS);
    let prompt = truncate_multiline(&item.prompt, QUESTION_PROMPT_MAX_CHARS);
    format!(
        "[协作提问待处理] 子会话「{title}」（child_id: {}）发起普通提问（request_id: {}）：\n{prompt}\n请调用 `mesh_team_decide_request` 回答（action=\"answer\"）或上报给人处理（action=\"escalate\"）；{timeout_secs} 秒内未处理将自动上报给人。",
        item.child_id, item.request_id,
    )
}

fn truncate_multiline(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn batch_footer(remaining_turns: usize) -> String {
    if remaining_turns == 0 {
        String::new()
    } else {
        format!(
            "- 其余 {remaining_turns} 轮仍保持未处理，待本轮完成后继续投递（也可先调 `mesh_team_list_children` 查看）。\n"
        )
    }
}
