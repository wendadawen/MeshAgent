//! 线性空间 Myers 行级 diff 与标准多 hunk unified diff 格式化器。
//!
//! 相比“仅裁剪公共首尾”的简化做法，本模块会在多处分散改动的大文件上生成精确的
//! 紧凑多 hunk unified diff（上下文 3 行），并在超大变更触及体量上限时按删/增
//! 公平分配预算且始终保持 `@@` 头与实际输出行一致，避免把正常编辑截断成假“全删”。

use std::collections::HashMap;

const CONTEXT_LINES: usize = 3;
const MAX_MYERS_D: usize = 1500;
const MAX_DIFF_LINES: usize = 1200;
const MAX_DIFF_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

#[derive(Clone, Copy, Debug)]
struct Snake {
    x_start: usize,
    y_start: usize,
    x_end: usize,
    y_end: usize,
}

struct HunkWriter<'a> {
    old_lines: &'a [&'a str],
    new_lines: &'a [&'a str],
    rem_lines: usize,
    rem_bytes: usize,
    out: String,
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.lines().collect()
}

/// 将单文件前后文本转为标准多 hunk unified diff（上下文 3 行；严格区分 `None` 文件不存在与 `Some("")` 空文本）。
pub(crate) fn format_text_diff(
    path: &str,
    old_text: Option<&str>,
    new_text: Option<&str>,
) -> Option<String> {
    let clean_path = path.trim();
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
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    if prefix == old_mid_end && prefix == new_mid_end {
        return None;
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

fn format_whole_file_diff(clean_path: &str, lines: &[&str], added: bool, dev_null: bool) -> String {
    let mut body = String::new();
    let mut count = 0usize;
    let prefix_char = if added { '+' } else { '-' };
    for line in lines.iter().take(MAX_DIFF_LINES) {
        if count > 0 && body.len() + line.len() + 2 > MAX_DIFF_BYTES {
            break;
        }
        body.push(prefix_char);
        body.push_str(line);
        body.push('\n');
        count += 1;
    }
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
    let new_start = usize::from(count > 0);
    let header = if added {
        format!("--- {old_file}\n+++ {new_file}\n@@ -0,0 +{new_start},{count} @@\n")
    } else {
        format!("--- {old_file}\n+++ {new_file}\n@@ -{new_start},{count} +0,0 @@\n")
    };
    let mut out = String::with_capacity(header.len() + body.len());
    out.push_str(&header);
    out.push_str(&body);
    out.trim_end_matches('\n').to_owned()
}

fn compute_mid_ops(
    old_mid: &[&str],
    new_mid: &[&str],
    old_off: usize,
    new_off: usize,
    out: &mut Vec<EditOp>,
) {
    if old_mid.is_empty() {
        for j in 0..new_mid.len() {
            out.push(EditOp::Insert(new_off + j));
        }
        return;
    }
    if new_mid.is_empty() {
        for i in 0..old_mid.len() {
            out.push(EditOp::Delete(old_off + i));
        }
        return;
    }
    let mut intern: HashMap<&str, u32> = HashMap::with_capacity(old_mid.len() + new_mid.len());
    let mut next_id = 0u32;
    let mut a_ids = Vec::with_capacity(old_mid.len());
    for &line in old_mid {
        let id = *intern.entry(line).or_insert_with(|| {
            let cur = next_id;
            next_id = next_id.saturating_add(1);
            cur
        });
        a_ids.push(id);
    }
    let mut b_ids = Vec::with_capacity(new_mid.len());
    for &line in new_mid {
        let id = *intern.entry(line).or_insert_with(|| {
            let cur = next_id;
            next_id = next_id.saturating_add(1);
            cur
        });
        b_ids.push(id);
    }
    myers_diff(&a_ids, &b_ids, old_off, new_off, out);
}

fn emit_replace(n: usize, m: usize, a_off: usize, b_off: usize, out: &mut Vec<EditOp>) {
    for i in 0..n {
        out.push(EditOp::Delete(a_off + i));
    }
    for j in 0..m {
        out.push(EditOp::Insert(b_off + j));
    }
}

fn myers_diff(a: &[u32], b: &[u32], a_off: usize, b_off: usize, out: &mut Vec<EditOp>) {
    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        out.push(EditOp::Equal(a_off + prefix, b_off + prefix));
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < a.len()
        && suffix + prefix < b.len()
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    let a_mid_off = a_off + prefix;
    let b_mid_off = b_off + prefix;
    let n = a_mid.len();
    let m = b_mid.len();

    if n == 0 {
        for j in 0..m {
            out.push(EditOp::Insert(b_mid_off + j));
        }
    } else if m == 0 {
        for i in 0..n {
            out.push(EditOp::Delete(a_mid_off + i));
        }
    } else if n == 1 && m == 1 {
        emit_replace(1, 1, a_mid_off, b_mid_off, out);
    } else if let Some(snake) = find_middle_snake(a_mid, b_mid)
        && (snake.x_start < n || snake.y_start < m)
        && (snake.x_end > 0 || snake.y_end > 0)
    {
        myers_diff(
            &a_mid[..snake.x_start],
            &b_mid[..snake.y_start],
            a_mid_off,
            b_mid_off,
            out,
        );
        for k in 0..snake.x_end.saturating_sub(snake.x_start) {
            out.push(EditOp::Equal(
                a_mid_off + snake.x_start + k,
                b_mid_off + snake.y_start + k,
            ));
        }
        myers_diff(
            &a_mid[snake.x_end..],
            &b_mid[snake.y_end..],
            a_mid_off + snake.x_end,
            b_mid_off + snake.y_end,
            out,
        );
    } else {
        emit_replace(n, m, a_mid_off, b_mid_off, out);
    }

    for k in 0..suffix {
        out.push(EditOp::Equal(
            a_off + a.len() - suffix + k,
            b_off + b.len() - suffix + k,
        ));
    }
}

fn step_diagonal(
    v: &[isize],
    off: isize,
    d: isize,
    k: isize,
    n: usize,
    m: usize,
) -> Option<(usize, usize)> {
    let ni = n as isize;
    let mi = m as isize;
    let right = if k > -d {
        let prev = v[(k - 1 + off) as usize];
        let x = prev + 1;
        let y = x - k;
        (prev >= 0 && x <= ni && y >= 0 && y <= mi).then_some((x as usize, y as usize))
    } else {
        None
    };
    let down = if k < d {
        let prev = v[(k + 1 + off) as usize];
        let x = prev;
        let y = x - k;
        (prev >= 0 && x <= ni && y >= 0 && y <= mi).then_some((x as usize, y as usize))
    } else {
        None
    };
    match (right, down) {
        (Some(r), Some(dn)) => Some(if r.0 > dn.0 { r } else { dn }),
        (Some(r), None) => Some(r),
        (None, Some(dn)) => Some(dn),
        (None, None) => None,
    }
}

fn find_middle_snake(a: &[u32], b: &[u32]) -> Option<Snake> {
    let n = a.len();
    let m = b.len();
    let delta = (n as isize) - (m as isize);
    let odd = (delta & 1) != 0;
    let limit_d = (n + m).div_ceil(2).min(MAX_MYERS_D);
    let off = (limit_d + 1) as isize;
    let size = 2 * limit_d + 3;
    let mut vf = vec![-1isize; size];
    let mut vb = vec![-1isize; size];
    vf[off as usize] = 0;
    vb[off as usize] = 0;

    for d in 1..=(limit_d as isize) {
        let mut kf = -d;
        while kf <= d {
            if let Some((x_start, y_start)) = step_diagonal(&vf, off, d, kf, n, m) {
                let mut x = x_start;
                let mut y = y_start;
                while x < n && y < m && a[x] == b[y] {
                    x += 1;
                    y += 1;
                }
                vf[(kf + off) as usize] = x as isize;
                if odd {
                    let kb = delta - kf;
                    if kb >= -(d - 1) && kb <= (d - 1) {
                        let rx = vb[(kb + off) as usize];
                        if rx >= 0 && (x as isize) + rx >= n as isize {
                            return Some(Snake {
                                x_start,
                                y_start,
                                x_end: x,
                                y_end: y,
                            });
                        }
                    }
                }
            } else {
                vf[(kf + off) as usize] = -1;
            }
            kf += 2;
        }

        let mut kb = -d;
        while kb <= d {
            if let Some((rx_start, ry_start)) = step_diagonal(&vb, off, d, kb, n, m) {
                let mut rx = rx_start;
                let mut ry = ry_start;
                while rx < n && ry < m && a[n - 1 - rx] == b[m - 1 - ry] {
                    rx += 1;
                    ry += 1;
                }
                vb[(kb + off) as usize] = rx as isize;
                if !odd {
                    let kf = delta - kb;
                    if kf >= -d && kf <= d {
                        let xf = vf[(kf + off) as usize];
                        if xf >= 0 && xf + (rx as isize) >= n as isize {
                            return Some(Snake {
                                x_start: n - rx,
                                y_start: m - ry,
                                x_end: n - rx_start,
                                y_end: m - ry_start,
                            });
                        }
                    }
                }
            } else {
                vb[(kb + off) as usize] = -1;
            }
            kb += 2;
        }
    }
    None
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
        let mut del_total = 0usize;
        let mut ins_total = 0usize;
        let mut ctx_total = 0usize;
        let mut full_bytes = 0usize;
        for &op in hunk_ops {
            match op {
                EditOp::Equal(i, _) => {
                    ctx_total += 1;
                    full_bytes += self.old_lines[i].len() + 2;
                }
                EditOp::Delete(i) => {
                    del_total += 1;
                    full_bytes += self.old_lines[i].len() + 2;
                }
                EditOp::Insert(j) => {
                    ins_total += 1;
                    full_bytes += self.new_lines[j].len() + 2;
                }
            }
        }

        let fits_lines = hunk_ops.len() <= self.rem_lines;
        let fits_bytes = full_bytes <= self.rem_bytes;
        let (ctx_budget, del_budget, ins_budget, del_byte_cap, ins_byte_cap) =
            if fits_lines && fits_bytes {
                (ctx_total, del_total, ins_total, usize::MAX, usize::MAX)
            } else {
                let line_cap = self.rem_lines.min(hunk_ops.len());
                let ctx_keep = ctx_total.min(line_cap / 8).min(6);
                let change_cap = line_cap.saturating_sub(ctx_keep);
                let half = change_cap / 2;
                let (d_cap, i_cap) = if del_total <= half {
                    (del_total, ins_total.min(change_cap - del_total))
                } else if ins_total <= change_cap - half {
                    (del_total.min(change_cap - ins_total), ins_total)
                } else {
                    (half, change_cap - half)
                };
                let half_bytes = (self.rem_bytes / 2).max(1024);
                (ctx_keep, d_cap, i_cap, half_bytes, half_bytes)
            };

        let mut body = String::new();
        let mut ctx_used = 0usize;
        let mut del_used = 0usize;
        let mut ins_used = 0usize;
        let mut del_bytes = 0usize;
        let mut ins_bytes = 0usize;

        for &op in hunk_ops {
            match op {
                EditOp::Equal(i, _) => {
                    let line = self.old_lines[i];
                    if ctx_used >= ctx_budget
                        || (!fits_bytes && body.len() + line.len() + 2 > self.rem_bytes)
                    {
                        continue;
                    }
                    body.push(' ');
                    body.push_str(line);
                    body.push('\n');
                    ctx_used += 1;
                }
                EditOp::Delete(i) => {
                    let line = self.old_lines[i];
                    let cost = line.len() + 2;
                    if del_used >= del_budget || (del_used > 0 && del_bytes + cost > del_byte_cap) {
                        continue;
                    }
                    body.push('-');
                    body.push_str(line);
                    body.push('\n');
                    del_used += 1;
                    del_bytes += cost;
                }
                EditOp::Insert(j) => {
                    let line = self.new_lines[j];
                    let cost = line.len() + 2;
                    if ins_used >= ins_budget || (ins_used > 0 && ins_bytes + cost > ins_byte_cap) {
                        continue;
                    }
                    body.push('+');
                    body.push_str(line);
                    body.push('\n');
                    ins_used += 1;
                    ins_bytes += cost;
                }
            }
        }

        let emitted = ctx_used + del_used + ins_used;
        if emitted == 0 {
            return false;
        }
        let old_count = ctx_used + del_used;
        let new_count = ctx_used + ins_used;
        let old_start = if old_count == 0 { old_pos } else { old_pos + 1 };
        let new_start = if new_count == 0 { new_pos } else { new_pos + 1 };
        let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n");
        self.out.push_str(&header);
        self.out.push_str(&body);
        self.rem_lines = self.rem_lines.saturating_sub(emitted);
        self.rem_bytes = self.rem_bytes.saturating_sub(header.len() + body.len());
        fits_lines && fits_bytes
    }
}

#[cfg(test)]
#[path = "line_diff_tests.rs"]
mod tests;
