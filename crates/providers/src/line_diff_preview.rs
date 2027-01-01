//! 只在补丁超限时裁剪。先按文件和 hunk 分配预算，再保证替换两侧都有可读内容。

use super::{MAX_DIFF_BYTES, MAX_DIFF_LINES, fair_split, truncate_line_bytes};

const PARTIAL: &str = "\n… 仅显示部分差异";

pub(crate) fn patch_preview(patch: String) -> String {
    if patch.len() <= MAX_DIFF_BYTES && patch.lines().count() <= MAX_DIFF_LINES {
        return patch;
    }
    let mut files = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut git_header = false;
    let mut lines = patch.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let git = line.starts_with("diff --git ");
        let pair =
            line.starts_with("--- ") && lines.peek().is_some_and(|next| next.starts_with("+++ "));
        if git || (pair && !git_header) {
            if offset > start {
                files.push(&patch[start..offset]);
            }
            start = offset;
        }
        if git || pair || line.starts_with("@@ ") {
            git_header = git;
        }
        offset += line.len();
    }
    files.push(&patch[start..]);
    let mut out = String::new();
    let cap = MAX_DIFF_BYTES - PARTIAL.len();
    let mut left = MAX_DIFF_LINES;
    for (i, file) in files.iter().enumerate() {
        let remaining = (files.len() - i).min(left / 5).min((cap - out.len()) / 128);
        if remaining == 0 {
            break;
        }
        let bytes = (cap - out.len()) / remaining;
        let count = left / remaining;
        let part = preview_file(file, bytes, count);
        left = left.saturating_sub(part.lines().count());
        out.push_str(&part);
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out.push_str(PARTIAL);
    out
}

fn preview_file(file: &str, bytes: usize, lines: usize) -> String {
    if file.len() <= bytes && file.lines().count() <= lines {
        return file.to_owned();
    }
    let mut starts: Vec<_> = file
        .match_indices("@@ ")
        .filter_map(|(i, _)| (i == 0 || file.as_bytes()[i - 1] == b'\n').then_some(i))
        .collect();
    let Some(&first) = starts.first() else {
        let mut end = bytes.min(file.len());
        while !file.is_char_boundary(end) {
            end -= 1;
        }
        if end < file.len() {
            end = file[..end].rfind('\n').map_or(0, |i| i + 1);
        }
        return file[..end].split_inclusive('\n').take(lines).collect();
    };
    if first + 72 > bytes {
        return String::new();
    }
    let mut out = file[..first].to_owned();
    let mut left = lines.saturating_sub(out.lines().count());
    starts.push(file.len());
    for (i, pair) in starts.windows(2).enumerate() {
        let remaining = (starts.len() - 1 - i)
            .min(left / 3)
            .min((bytes - out.len()) / 72);
        if remaining == 0 {
            break;
        }
        let hunk = &file[pair[0]..pair[1]];
        let cap = (bytes - out.len()) / remaining;
        let count = left / remaining;
        if hunk.len() <= cap && hunk.lines().count() <= count {
            out.push_str(hunk);
            left -= hunk.lines().count();
        } else if let Some(part) = preview_hunk(hunk, cap, count) {
            left -= part.lines().count();
            out.push_str(&part);
        }
    }
    out
}

fn preview_hunk(hunk: &str, cap: usize, count: usize) -> Option<String> {
    let (header, body) = hunk.split_once('\n')?;
    let mut ranges = header.split_whitespace().skip(1);
    let mut start = || {
        ranges
            .next()?
            .get(1..)?
            .split(',')
            .next()?
            .parse::<usize>()
            .ok()
    };
    let (old, new) = (start()?, start()?);
    let mut lines = body.split_terminator('\n').peekable();
    let mut skip = 0;
    while lines.peek()?.starts_with(' ') {
        lines.next();
        skip += 1;
    }
    let changes: Vec<_> = lines
        .take_while(|s| s.starts_with(['-', '+', '\\']))
        .collect();
    let need = |tag: char| {
        changes
            .iter()
            .filter(|line| line.starts_with(tag))
            .map(|line| line.len() + 1)
            .sum::<usize>()
    };
    let markers = changes
        .iter()
        .filter(|line| line.starts_with("\\ No newline"))
        .take(2)
        .count();
    let marker_bytes = markers * super::NO_NL.len();
    let (delete_bytes, insert_bytes) =
        fair_split(cap.saturating_sub(64 + marker_bytes), need('-'), need('+'));
    let dels = changes.iter().filter(|line| line.starts_with('-')).count();
    let adds = changes.iter().filter(|line| line.starts_with('+')).count();
    let (delete_lines, insert_lines) = fair_split(count.saturating_sub(1 + markers), dels, adds);
    let mut bytes = [delete_bytes, insert_bytes];
    let mut used = [0usize; 2];
    let mut shown = String::new();
    let mut emitted = false;
    let mut marker_count = 0;
    for line in changes {
        if line.starts_with('\\') {
            if emitted && marker_count < 2 && line.starts_with("\\ No newline") {
                shown.push_str(super::NO_NL);
                marker_count += 1;
            }
            emitted = false;
            continue;
        }
        emitted = false;
        let side = usize::from(line.starts_with('+'));
        let rem = bytes[side];
        if used[side] >= [delete_lines, insert_lines][side] || rem < 2 {
            continue;
        }
        if line.len() + 1 > rem && used[side] > 0 {
            bytes[side] = 0;
            continue;
        }
        if rem < 5 && line.len() + 1 > rem {
            return None;
        }
        let text = truncate_line_bytes(line, rem - 1);
        shown.push_str(&text);
        shown.push('\n');
        bytes[side] -= text.len() + 1;
        used[side] += 1;
        emitted = true;
    }
    let [del, add] = used;
    if (dels > 0 && del == 0) || (adds > 0 && add == 0) || del + add == 0 {
        return None;
    }
    let old = old
        .saturating_add(skip)
        .saturating_sub(usize::from(del == 0 && skip > 0));
    let new = new
        .saturating_add(skip)
        .saturating_sub(usize::from(add == 0 && skip > 0));
    Some(format!("@@ -{old},{del} +{new},{add} @@\n{shown}"))
}
