//! 线性空间 Myers 行级 diff 与标准多 hunk unified diff 格式化器。
//!
//! 相比“仅裁剪公共首尾”的简化做法，本模块会在多处分散改动的大文件上生成精确的
//! 紧凑多 hunk unified diff（上下文 3 行），并在超大变更触及体量上限时按删/增
//! 公平分配预算且始终保持 `@@` 头与实际输出行一致，避免把正常编辑截断成假“全删”。

use std::borrow::Cow;

#[cfg(test)]
use crate::line_diff_myers::myers_diff;
use crate::line_diff_myers::{EditOp, compute_mid_ops};

const CONTEXT_LINES: usize = 3;
const NO_NL: &str = "\\ No newline at end of file\n";
const MAX_DIFF_LINES: usize = 1200;
const MAX_DIFF_BYTES: usize = 48 * 1024;
#[path = "line_diff_preview.rs"]
mod preview;
pub(crate) use preview::patch_preview;

const MAX_DIFF_PATH_BYTES: usize = 1024;

/// 清洗并截断补丁文件路径，防止 `\n`/`\r`/`\0` 注入伪造 diff 文件头或撑破体量护栏。
pub(crate) fn sanitize_diff_path(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= MAX_DIFF_PATH_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_DIFF_PATH_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

/// 按 UTF-8 字符边界安全截断超长单行，确保单行极大文本（如压缩 JS）不撑破 48 KiB 护栏。
fn truncate_line_bytes(line: &str, max_bytes: usize) -> Cow<'_, str> {
    if line.len() <= max_bytes {
        return Cow::Borrowed(line);
    }
    const ELLIPSIS: &str = "…";
    if max_bytes <= ELLIPSIS.len() {
        let mut end = max_bytes.min(line.len());
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        return Cow::Owned(line[..end].to_owned());
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&line[..end]);
    out.push_str(ELLIPSIS);
    Cow::Owned(out)
}

/// 将单文件前后文本转为标准多 hunk unified diff（上下文 3 行；严格区分 `None` 文件不存在与 `Some("")` 空文本）。
pub(crate) fn format_text_diff(
    path: &str,
    old_text: Option<&str>,
    new_text: Option<&str>,
) -> Option<String> {
    let clean_path = sanitize_diff_path(path);
    let clean_path = clean_path.as_str();
    if clean_path.is_empty() {
        return None;
    }
    if old_text == new_text {
        return None;
    }
    let old = old_text.unwrap_or_default();
    let new = new_text.unwrap_or_default();
    // 让换行符参与前后缀裁剪和 Myers 行比较。
    let old_lines: Vec<_> = old.split_inclusive('\n').collect();
    let new_lines: Vec<_> = new.split_inclusive('\n').collect();
    let old_path = old_text.map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{clean_path}"));
    let new_path = new_text.map_or_else(|| "/dev/null".to_owned(), |_| format!("b/{clean_path}"));
    let mut out = format!("--- {old_path}\n+++ {new_path}\n");
    if old_lines.is_empty() && new_lines.is_empty() {
        out.push_str("@@ -0,0 +0,0 @@");
        return Some(out);
    }
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    let lead_start = prefix.saturating_sub(CONTEXT_LINES);
    let trail_len = CONTEXT_LINES.min(suffix);

    let mut ops = Vec::with_capacity(
        (prefix - lead_start) + (old_mid_end - prefix) + (new_mid_end - prefix) + trail_len,
    );
    for idx in lead_start..prefix {
        ops.push(EditOp::Equal(idx, idx));
    }
    compute_mid_ops(
        &old_lines[prefix..old_mid_end],
        &new_lines[prefix..new_mid_end],
        prefix,
        prefix,
        &mut ops,
    );
    for k in 0..trail_len {
        ops.push(EditOp::Equal(old_mid_end + k, new_mid_end + k));
    }

    let mut cursor = 0;
    let (mut old_pos, mut new_pos) = (lead_start, lead_start);
    for (start, end) in group_hunks(&ops) {
        let gap = start - cursor;
        old_pos += gap;
        new_pos += gap;
        let hunk = &ops[start..end];
        let old_count = hunk
            .iter()
            .filter(|op| !matches!(op, EditOp::Insert(_)))
            .count();
        let new_count = hunk
            .iter()
            .filter(|op| !matches!(op, EditOp::Delete(_)))
            .count();
        let a = old_pos + usize::from(old_count > 0);
        let b = new_pos + usize::from(new_count > 0);
        out.push_str(&format!("@@ -{a},{old_count} +{b},{new_count} @@\n"));
        for &op in hunk {
            let (tag, line) = match op {
                EditOp::Equal(i, _) => (' ', old_lines[i]),
                EditOp::Insert(j) => ('+', new_lines[j]),
                EditOp::Delete(i) => ('-', old_lines[i]),
            };
            out.push(tag);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push('\n');
                if old.ends_with('\n') != new.ends_with('\n') {
                    out.push_str(NO_NL);
                }
            }
        }
        cursor = end;
        old_pos += old_count;
        new_pos += new_count;
    }
    out.pop();
    Some(patch_preview(out))
}

fn group_hunks(ops: &[EditOp]) -> Vec<(usize, usize)> {
    let mut hunks = Vec::new();
    let mut idx = 0usize;
    while idx < ops.len() {
        if matches!(ops[idx], EditOp::Equal(_, _)) {
            idx += 1;
            continue;
        }
        let start = idx.saturating_sub(CONTEXT_LINES);
        let mut last_change = idx;
        idx += 1;
        while idx < ops.len() {
            if !matches!(ops[idx], EditOp::Equal(_, _)) {
                last_change = idx;
                idx += 1;
            } else if idx - last_change > 2 * CONTEXT_LINES {
                break;
            } else {
                idx += 1;
            }
        }
        let end = (last_change + CONTEXT_LINES + 1).min(ops.len());
        hunks.push((start, end));
        idx = end;
    }
    hunks
}

fn fair_split(budget: usize, left_need: usize, right_need: usize) -> (usize, usize) {
    let half = budget / 2;
    if left_need <= half {
        (left_need, right_need.min(budget.saturating_sub(left_need)))
    } else if right_need <= budget.saturating_sub(half) {
        (left_need.min(budget.saturating_sub(right_need)), right_need)
    } else {
        (half, budget.saturating_sub(half))
    }
}

#[cfg(test)]
#[path = "line_diff_tests.rs"]
mod tests;
