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
const MAX_DIFF_LINES: usize = 1200;
const MAX_DIFF_BYTES: usize = 48 * 1024;
const HUNK_HEADER_RESERVE: usize = 48;

struct HunkWriter<'a> {
    old_lines: &'a [&'a str],
    new_lines: &'a [&'a str],
    old_has_nl: bool,
    new_has_nl: bool,
    rem_lines: usize,
    rem_bytes: usize,
    out: String,
}

/// 仅剥离单个末尾 `'\n'` 并按 `'\n'` 切分，保留 `'\r'` 以识别 CRLF/LF 换行符改动。
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect()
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
    let clean_path = crate::diff_util::sanitize_diff_path(path);
    let clean_path = clean_path.as_str();
    if clean_path.is_empty() {
        return None;
    }
    let (old, new) = match (old_text, new_text) {
        (None, None) => return None,
        (None, Some(new)) => {
            let new_lines = split_lines(new);
            return Some(format_whole_file_diff(clean_path, &new_lines, true, true));
        }
        (Some(old), None) => {
            let old_lines = split_lines(old);
            return Some(format_whole_file_diff(clean_path, &old_lines, false, true));
        }
        (Some(old), Some(new)) => {
            if old == new {
                return None;
            }
            (old, new)
        }
    };

    let old_lines = split_lines(old);
    let new_lines = split_lines(new);

    if old_lines.is_empty() && new_lines.is_empty() {
        return None;
    }
    if old_lines.is_empty() {
        return Some(format_whole_file_diff(clean_path, &new_lines, true, false));
    }
    if new_lines.is_empty() {
        return Some(format_whole_file_diff(clean_path, &old_lines, false, false));
    }

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let old_has_nl = old.ends_with('\n');
    let new_has_nl = new.ends_with('\n');
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    if old_has_nl != new_has_nl && suffix > 0 {
        // 尾换行状态不同时末行不可作为 Equal 合并，必须纳入 diff 区间输出 No newline 标记。
        suffix -= 1;
    }

    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    if prefix == old_mid_end && prefix == new_mid_end {
        return (old_has_nl != new_has_nl)
            .then(|| format_trailing_newline_diff(clean_path, &old_lines, old_has_nl, new_has_nl));
    }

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

    let hunks = group_hunks(&ops);
    if hunks.is_empty() {
        return None;
    }

    let header = format!("--- a/{clean_path}\n+++ b/{clean_path}\n");
    let mut writer = HunkWriter {
        old_lines: &old_lines,
        new_lines: &new_lines,
        old_has_nl,
        new_has_nl,
        rem_lines: MAX_DIFF_LINES,
        rem_bytes: MAX_DIFF_BYTES.saturating_sub(header.len()),
        out: header,
    };
    let mut cursor = 0usize;
    let mut old_pos = lead_start;
    let mut new_pos = lead_start;

    for (h_start, h_end) in hunks {
        while cursor < h_start {
            match ops[cursor] {
                EditOp::Equal(_, _) => {
                    old_pos += 1;
                    new_pos += 1;
                }
                EditOp::Delete(_) => old_pos += 1,
                EditOp::Insert(_) => new_pos += 1,
            }
            cursor += 1;
        }
        if writer.rem_lines == 0 || writer.rem_bytes == 0 {
            break;
        }
        if !writer.emit_hunk(&ops[h_start..h_end], old_pos, new_pos) {
            break;
        }
    }

    Some(writer.out.trim_end_matches('\n').to_owned())
}

fn format_trailing_newline_diff(
    clean_path: &str,
    lines: &[&str],
    old_has_nl: bool,
    new_has_nl: bool,
) -> String {
    const NO_NL: &str = "\\ No newline at end of file\n";
    let Some(&last_line) = lines.last() else {
        return String::new();
    };
    let last = lines.len() - 1;
    let file_hdr = format!("--- a/{clean_path}\n+++ b/{clean_path}\n");
    let budget = MAX_DIFF_BYTES.saturating_sub(file_hdr.len() + HUNK_HEADER_RESERVE);
    let marker_bytes = (usize::from(!old_has_nl) + usize::from(!new_has_nl)) * NO_NL.len();
    let tail_reserve = (budget / 2).max(marker_bytes + 64).min(budget);
    let mut ctx_rem = budget.saturating_sub(tail_reserve);
    let mut ctx_start = last;
    for idx in (last.saturating_sub(CONTEXT_LINES)..last).rev() {
        let cost = lines[idx].len() + 2;
        if cost > ctx_rem {
            break;
        }
        ctx_rem -= cost;
        ctx_start = idx;
    }
    let count = last - ctx_start + 1;
    let mut out = format!(
        "{file_hdr}@@ -{},{} +{},{} @@\n",
        ctx_start + 1,
        count,
        ctx_start + 1,
        count,
    );
    for &line in &lines[ctx_start..last] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    let rem = MAX_DIFF_BYTES.saturating_sub(out.len());
    let per_side = rem.saturating_sub(marker_bytes).saturating_sub(4) / 2;
    let last_text = truncate_line_bytes(last_line, per_side);
    out.push('-');
    out.push_str(&last_text);
    out.push('\n');
    if !old_has_nl {
        out.push_str(NO_NL);
    }
    out.push('+');
    out.push_str(&last_text);
    out.push('\n');
    if !new_has_nl {
        out.push_str(NO_NL);
    }
    out.trim_end_matches('\n').to_owned()
}

fn format_whole_file_diff(clean_path: &str, lines: &[&str], added: bool, dev_null: bool) -> String {
    let old_file = if added && dev_null {
        "/dev/null".to_owned()
    } else {
        format!("a/{clean_path}")
    };
    let new_file = if !added && dev_null {
        "/dev/null".to_owned()
    } else {
        format!("b/{clean_path}")
    };
    let file_hdr = format!("--- {old_file}\n+++ {new_file}\n");
    let body_cap = MAX_DIFF_BYTES.saturating_sub(file_hdr.len() + HUNK_HEADER_RESERVE);
    let mut body = String::new();
    let mut count = 0usize;
    let prefix_char = if added { '+' } else { '-' };
    for line in lines.iter().take(MAX_DIFF_LINES) {
        let rem = body_cap.saturating_sub(body.len());
        if rem <= 2 {
            break;
        }
        let text = if line.len() + 2 <= rem {
            Cow::Borrowed(*line)
        } else if count == 0 {
            truncate_line_bytes(line, rem - 2)
        } else {
            break;
        };
        body.push(prefix_char);
        body.push_str(&text);
        body.push('\n');
        count += 1;
    }
    let start = usize::from(count > 0);
    let hunk_hdr = if added {
        format!("@@ -0,0 +{start},{count} @@\n")
    } else {
        format!("@@ -{start},{count} +0,0 @@\n")
    };
    let mut out = String::with_capacity(file_hdr.len() + hunk_hdr.len() + body.len());
    out.push_str(&file_hdr);
    out.push_str(&hunk_hdr);
    out.push_str(&body);
    out.trim_end_matches('\n').to_owned()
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

impl HunkWriter<'_> {
    fn emit_hunk(&mut self, hunk_ops: &[EditOp], old_pos: usize, new_pos: usize) -> bool {
        const NO_NL: &str = "\\ No newline at end of file\n";
        let nl_changed = self.old_has_nl != self.new_has_nl;
        let body_cap = self.rem_bytes.saturating_sub(HUNK_HEADER_RESERVE);
        if body_cap <= 2 {
            return false;
        }
        let (mut del_total, mut ins_total, mut ctx_total) = (0usize, 0usize, 0usize);
        let (mut del_total_b, mut ins_total_b, mut ctx_total_b) = (0usize, 0usize, 0usize);
        for (pos, &op) in hunk_ops.iter().enumerate() {
            match op {
                EditOp::Equal(i, j) => {
                    if nl_changed
                        && i + 1 == self.old_lines.len()
                        && j + 1 == self.new_lines.len()
                        && pos + 1 == hunk_ops.len()
                    {
                        del_total += 1;
                        ins_total += 1;
                        let extra = usize::from(!self.old_has_nl) + usize::from(!self.new_has_nl);
                        del_total_b += self.old_lines[i].len() + 2 + extra * NO_NL.len();
                        ins_total_b += self.new_lines[j].len() + 2;
                    } else {
                        ctx_total += 1;
                        ctx_total_b += self.old_lines[i].len() + 2;
                    }
                }
                EditOp::Delete(i) => {
                    del_total += 1;
                    del_total_b += self.old_lines[i].len() + 2;
                }
                EditOp::Insert(j) => {
                    ins_total += 1;
                    ins_total_b += self.new_lines[j].len() + 2;
                }
            }
        }
        let full_bytes = ctx_total_b + del_total_b + ins_total_b;
        let fits_lines = ctx_total + del_total + ins_total <= self.rem_lines;
        let fits_bytes = full_bytes <= body_cap;
        let (ctx_budget, del_budget, ins_budget, ctx_cap, del_cap, ins_cap) =
            if fits_lines && fits_bytes {
                (
                    ctx_total, del_total, ins_total, body_cap, body_cap, body_cap,
                )
            } else {
                let line_cap = self.rem_lines.min(hunk_ops.len());
                let ctx_keep = ctx_total.min(line_cap / 8).min(6);
                let chg_lines = line_cap.saturating_sub(ctx_keep);
                let (d_cap, i_cap) = fair_split(chg_lines, del_total, ins_total);
                let ctx_b = ctx_total_b.min(body_cap / 8);
                let (db_cap, ib_cap) =
                    fair_split(body_cap.saturating_sub(ctx_b), del_total_b, ins_total_b);
                (ctx_keep, d_cap, i_cap, ctx_b, db_cap, ib_cap)
            };

        let mut body = String::new();
        let (mut ctx_used, mut del_used, mut ins_used) = (0usize, 0usize, 0usize);
        let (mut ctx_b, mut del_b, mut ins_b) = (0usize, 0usize, 0usize);
        let mut eff_old_pos = old_pos;
        let mut eff_new_pos = new_pos;
        let mut del_stopped = false;
        let mut ins_stopped = false;
        let mut truncated_change = false;
        let mut complete = true;
        for &op in hunk_ops {
            let emitted = ctx_used + del_used + ins_used;
            match op {
                EditOp::Equal(i, j) => {
                    let is_old_last = i + 1 == self.old_lines.len();
                    let is_new_last = j + 1 == self.new_lines.len();
                    if nl_changed && is_old_last && is_new_last {
                        let line = self.old_lines[i];
                        let marker_bytes = (usize::from(!self.old_has_nl)
                            + usize::from(!self.new_has_nl))
                            * NO_NL.len();
                        let cost = (line.len() + 2) * 2 + marker_bytes;
                        if emitted + 2 > self.rem_lines || body.len() + cost > body_cap {
                            complete = false;
                            break;
                        }
                        body.push('-');
                        body.push_str(line);
                        body.push('\n');
                        if !self.old_has_nl {
                            body.push_str(NO_NL);
                        }
                        body.push('+');
                        body.push_str(line);
                        body.push('\n');
                        if !self.new_has_nl {
                            body.push_str(NO_NL);
                        }
                        del_used += 1;
                        ins_used += 1;
                        del_b += line.len() + 2;
                        ins_b += line.len() + 2;
                        continue;
                    }
                    let line = self.old_lines[i];
                    let cost = line.len() + 2;
                    let over_budget = ctx_used >= ctx_budget
                        || (!fits_bytes
                            && (ctx_b + cost > ctx_cap || body.len() + cost > body_cap));
                    if over_budget || truncated_change {
                        if emitted == 0 {
                            // 仅在尚未输出任何行时跳过前置超大上下文，并同步前移 @@ 起始行号。
                            eff_old_pos += 1;
                            eff_new_pos += 1;
                            complete = false;
                            continue;
                        }
                        // 已开始输出后绝不丢弃中段上下文或拼接半截后续改动，直接在此干净截断。
                        complete = false;
                        break;
                    }
                    body.push(' ');
                    body.push_str(line);
                    body.push('\n');
                    ctx_used += 1;
                    ctx_b += cost;
                }
                EditOp::Delete(i) => {
                    if del_stopped || del_used >= del_budget {
                        truncated_change = true;
                        complete = false;
                        continue;
                    }
                    let needs_no_nl =
                        nl_changed && i + 1 == self.old_lines.len() && !self.old_has_nl;
                    let marker_len = if needs_no_nl { NO_NL.len() } else { 0 };
                    let rem = del_cap
                        .saturating_sub(del_b)
                        .min(body_cap.saturating_sub(body.len() + marker_len));
                    if let Some(cost) = push_change_line(
                        &mut body,
                        '-',
                        self.old_lines[i],
                        del_used,
                        del_budget,
                        rem,
                    ) {
                        if needs_no_nl {
                            body.push_str(NO_NL);
                        }
                        del_used += 1;
                        del_b += cost;
                    } else {
                        // 超长中间行截断后立即停止本侧后续短行，保持 hunk 连续性；但仍允许另一侧按公平配额输出。
                        del_stopped = true;
                        truncated_change = true;
                        complete = false;
                    }
                }
                EditOp::Insert(j) => {
                    if ins_stopped || ins_used >= ins_budget {
                        truncated_change = true;
                        complete = false;
                        continue;
                    }
                    let needs_no_nl =
                        nl_changed && j + 1 == self.new_lines.len() && !self.new_has_nl;
                    let marker_len = if needs_no_nl { NO_NL.len() } else { 0 };
                    let rem = ins_cap
                        .saturating_sub(ins_b)
                        .min(body_cap.saturating_sub(body.len() + marker_len));
                    if let Some(cost) = push_change_line(
                        &mut body,
                        '+',
                        self.new_lines[j],
                        ins_used,
                        ins_budget,
                        rem,
                    ) {
                        if needs_no_nl {
                            body.push_str(NO_NL);
                        }
                        ins_used += 1;
                        ins_b += cost;
                    } else {
                        ins_stopped = true;
                        truncated_change = true;
                        complete = false;
                    }
                }
            }
        }

        let emitted = ctx_used + del_used + ins_used;
        if emitted == 0 {
            return false;
        }
        let old_count = ctx_used + del_used;
        let new_count = ctx_used + ins_used;
        let old_start = if old_count == 0 {
            eff_old_pos
        } else {
            eff_old_pos + 1
        };
        let new_start = if new_count == 0 {
            eff_new_pos
        } else {
            eff_new_pos + 1
        };
        let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n");
        self.out.push_str(&header);
        self.out.push_str(&body);
        self.rem_lines = self.rem_lines.saturating_sub(emitted);
        self.rem_bytes = self.rem_bytes.saturating_sub(header.len() + body.len());
        complete && fits_lines && fits_bytes
    }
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

fn push_change_line(
    body: &mut String,
    prefix: char,
    line: &str,
    used: usize,
    line_budget: usize,
    rem_bytes: usize,
) -> Option<usize> {
    if used >= line_budget || rem_bytes <= 2 {
        return None;
    }
    let text = if line.len() + 2 <= rem_bytes {
        Cow::Borrowed(line)
    } else if used == 0 {
        truncate_line_bytes(line, rem_bytes - 2)
    } else {
        return None;
    };
    let cost = text.len() + 2;
    body.push(prefix);
    body.push_str(&text);
    body.push('\n');
    Some(cost)
}

#[cfg(test)]
#[path = "line_diff_tests.rs"]
mod tests;
