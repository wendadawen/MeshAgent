//! HTML5 极简词法扫描器：定位桥接脚本注入点并识别 `<meta http-equiv="refresh">` 自动跳转标签。

use std::ops::Range;

pub(super) struct HtmlScan {
    pub(super) insert_at: usize,
    pub(super) strip_ranges: Vec<Range<usize>>,
}

/// 单遍 HTML5 词法扫描：
/// - 正确跳过注释（`<!-->`/`<!--->`/`-->`/`--!>`）、假注释（`<!...>` 含普通 HTML 语境 `<![CDATA[`、`<?...>`，不解析引号）；
/// - 完整支持 `<script>` 双重转义态（`<!-- <script>...</script> -->`）及 `<style>`/`<textarea>`/`<title>`/`<noscript>`/`<xmp>`/`<noembed>`/`<noframes>`/`<template>`；
/// - 定位首个 `<head>`（含 `<head/attr>`）之后注入；无 `<head>` 时注入至首个 `<html ...>` 结束位置之后（绝不插到 `<html>` 之前破坏属性）；
/// - 收集全文所有真实 `<meta http-equiv="refresh">` 标签字节区间以便剔除。
pub(super) fn scan_html(html: &str) -> HtmlScan {
    let b = html.as_bytes();
    let mut i = 0usize;
    let mut doctype_end: Option<usize> = None;
    let mut html_end: Option<usize> = None;
    let mut head_end: Option<usize> = None;
    let mut seen_body = false;
    let mut template_depth = 0usize;
    let mut strip_ranges = Vec::new();

    while i < b.len() {
        let Some(rel_lt) = b[i..].iter().position(|&c| c == b'<') else {
            break;
        };
        i += rel_lt;

        if b[i..].starts_with(b"<!--") {
            i = skip_html_comment(b, i + 4);
            continue;
        }
        if starts_with_ignore_ascii_case(&b[i..], b"<!doctype")
            && b.get(i + 9).is_none_or(|c| is_html_space(*c) || *c == b'>')
        {
            match find_tag_end(b, i + 9) {
                Some(end_gt) => {
                    if template_depth == 0 && doctype_end.is_none() {
                        doctype_end = Some(end_gt + 1);
                    }
                    i = end_gt + 1;
                    continue;
                }
                None => break,
            }
        }
        // HTML5 假注释态（`<!...>` 含普通 HTML 语境下的 `<![CDATA[`，以及 `<?...>`）：不解析引号，遇首个 `>` 即结束。
        if matches!(b.get(i + 1), Some(b'!' | b'?')) {
            match b[i + 2..].iter().position(|&c| c == b'>') {
                Some(rel_gt) => {
                    i = i + 2 + rel_gt + 1;
                    continue;
                }
                None => break,
            }
        }
        if b.get(i + 1) == Some(&b'/') {
            let name_start = i + 2;
            let name_end = scan_tag_name_end(b, name_start);
            let Some(end_gt) = find_tag_end(b, name_end) else {
                break;
            };
            if b[name_start..name_end].eq_ignore_ascii_case(b"template")
                && is_tag_boundary(b.get(name_end).copied())
            {
                template_depth = template_depth.saturating_sub(1);
            }
            i = end_gt + 1;
            continue;
        }

        let name_start = i + 1;
        if !b.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        let name_end = scan_tag_name_end(b, name_start);
        let Some(tag_end) = find_tag_end(b, name_end) else {
            break;
        };
        let tag_name = &b[name_start..name_end];
        let boundary_ok = is_tag_boundary(b.get(name_end).copied());

        if boundary_ok && tag_name.eq_ignore_ascii_case(b"template") {
            template_depth += 1;
            i = tag_end + 1;
            continue;
        }

        if boundary_ok && template_depth == 0 {
            if tag_name.eq_ignore_ascii_case(b"html") && html_end.is_none() && !seen_body {
                html_end = Some(tag_end + 1);
            } else if tag_name.eq_ignore_ascii_case(b"head") && head_end.is_none() && !seen_body {
                head_end = Some(tag_end + 1);
            } else if tag_name.eq_ignore_ascii_case(b"body") {
                seen_body = true;
            } else if tag_name.eq_ignore_ascii_case(b"meta")
                && meta_has_refresh_equiv(&b[name_end..tag_end])
            {
                strip_ranges.push(i..tag_end + 1);
            }
        }

        i = tag_end + 1;
        if !boundary_ok {
            continue;
        }
        if tag_name.eq_ignore_ascii_case(b"script") {
            i = skip_script_raw_text(b, i);
        } else if is_raw_text_tag(tag_name) {
            i = skip_raw_text(b, i, tag_name);
        }
    }

    let insert_at = head_end.or(html_end).or(doctype_end).unwrap_or(0);
    HtmlScan {
        insert_at,
        strip_ranges,
    }
}

fn is_html_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
}

fn is_tag_boundary(c: Option<u8>) -> bool {
    c.is_some_and(|ch| ch == b'>' || ch == b'/' || is_html_space(ch))
}

fn scan_tag_name_end(b: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < b.len() && !matches!(b[end], b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c') {
        end += 1;
    }
    end
}

/// HTML5 注释结束规则：支持 `<!-->`、`<!--->`、`-->` 与 `--!>`。
fn skip_html_comment(b: &[u8], pos: usize) -> usize {
    if b.get(pos) == Some(&b'>') {
        return pos + 1;
    }
    if b[pos..].starts_with(b"->") {
        return pos + 2;
    }
    let mut i = pos;
    while i + 2 < b.len() {
        if b[i] == b'-' && b[i + 1] == b'-' {
            if b[i + 2] == b'>' {
                return i + 3;
            }
            if b[i + 2] == b'!' && b.get(i + 3) == Some(&b'>') {
                return i + 4;
            }
        }
        i += 1;
    }
    b.len()
}

fn is_raw_text_tag(tag_name: &[u8]) -> bool {
    tag_name.eq_ignore_ascii_case(b"style")
        || tag_name.eq_ignore_ascii_case(b"textarea")
        || tag_name.eq_ignore_ascii_case(b"title")
        || tag_name.eq_ignore_ascii_case(b"noscript")
        || tag_name.eq_ignore_ascii_case(b"xmp")
        || tag_name.eq_ignore_ascii_case(b"noembed")
        || tag_name.eq_ignore_ascii_case(b"noframes")
}

/// HTML5 `<script>` 原始文本扫描（完整支持 `<!-- <script>...</script> -->` 双重转义态）。
fn skip_script_raw_text(b: &[u8], mut i: usize) -> usize {
    let mut escaped = false;
    let mut double_escaped = false;
    while i < b.len() {
        if !escaped {
            if b[i..].starts_with(b"<!--") {
                escaped = true;
                i += 4;
                continue;
            }
            if let Some(after) = match_close_tag(b, i, b"script") {
                return after;
            }
        } else {
            if b[i..].starts_with(b"-->") {
                escaped = false;
                double_escaped = false;
                i += 3;
                continue;
            }
            if !double_escaped {
                if let Some(after) = match_close_tag(b, i, b"script") {
                    return after;
                }
                if match_open_script_tag(b, i) {
                    double_escaped = true;
                    i += 7;
                    continue;
                }
            } else if let Some(after) = match_close_tag(b, i, b"script") {
                // 双重转义态内的 `</script>` 仅退回单层转义态，不提前结束外层 `<script>`。
                double_escaped = false;
                i = after;
                continue;
            }
        }
        i += 1;
    }
    b.len()
}

fn match_open_script_tag(b: &[u8], i: usize) -> bool {
    starts_with_ignore_ascii_case(&b[i..], b"<script") && is_tag_boundary(b.get(i + 7).copied())
}

fn match_close_tag(b: &[u8], i: usize, close_name: &[u8]) -> Option<usize> {
    if b.get(i) != Some(&b'<') || b.get(i + 1) != Some(&b'/') {
        return None;
    }
    let start = i + 2;
    let end = start + close_name.len();
    if end <= b.len()
        && b[start..end].eq_ignore_ascii_case(close_name)
        && is_tag_boundary(b.get(end).copied())
    {
        return Some(find_tag_end(b, end).map_or(b.len(), |gt| gt + 1));
    }
    None
}

fn skip_raw_text(bytes: &[u8], mut i: usize, close_name: &[u8]) -> usize {
    while i < bytes.len() {
        let Some(rel_lt) = bytes[i..].iter().position(|&c| c == b'<') else {
            return bytes.len();
        };
        i += rel_lt;
        if let Some(after) = match_close_tag(bytes, i, close_name) {
            return after;
        }
        i += 1;
    }
    bytes.len()
}

fn find_tag_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => quote = Some(c),
            None if c == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

/// 严格按 HTML 属性语法解析 `<meta ...>` 属性列表，判断是否存在 `http-equiv="refresh"`。
fn meta_has_refresh_equiv(attrs: &[u8]) -> bool {
    let mut i = 0usize;
    while i < attrs.len() {
        while i < attrs.len() && (is_html_space(attrs[i]) || attrs[i] == b'/') {
            i += 1;
        }
        if i >= attrs.len() {
            break;
        }
        let name_start = i;
        while i < attrs.len() && !is_html_space(attrs[i]) && !matches!(attrs[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < attrs.len() && is_html_space(attrs[i]) {
            i += 1;
        }
        if i >= attrs.len() || attrs[i] != b'=' {
            continue;
        }
        i += 1;
        while i < attrs.len() && is_html_space(attrs[i]) {
            i += 1;
        }
        if i >= attrs.len() {
            break;
        }
        let value = if matches!(attrs[i], b'"' | b'\'') {
            let q = attrs[i];
            i += 1;
            let val_start = i;
            while i < attrs.len() && attrs[i] != q {
                i += 1;
            }
            let slice = &attrs[val_start..i];
            if i < attrs.len() {
                i += 1;
            }
            slice
        } else {
            let val_start = i;
            while i < attrs.len() && !is_html_space(attrs[i]) && attrs[i] != b'>' {
                i += 1;
            }
            &attrs[val_start..i]
        };
        if name.eq_ignore_ascii_case(b"http-equiv")
            && trim_ascii_space(value).eq_ignore_ascii_case(b"refresh")
        {
            return true;
        }
    }
    false
}

fn trim_ascii_space(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if is_html_space(first) {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = slice.split_last() {
        if is_html_space(last) {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

fn starts_with_ignore_ascii_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}
