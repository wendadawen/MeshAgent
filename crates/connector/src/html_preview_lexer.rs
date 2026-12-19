//! HTML5 极简词法扫描器：定位桥接脚本注入点并识别 `<meta http-equiv="refresh">` 自动跳转标签。

use std::ops::Range;

pub(super) struct HtmlScan {
    pub(super) insert_at: usize,
    pub(super) strip_ranges: Vec<Range<usize>>,
}

/// 单遍 HTML5 词法扫描：
/// - 正确跳过注释（`<!-->`/`<!--->`/`-->`/`--!>`）、假注释（`<!...>`、`<?...>`）与外部语境 `<![CDATA[...]]>`；
/// - 跟踪 `<svg>`/`<math>` 外部语境深度（外部语境内不进入 RAWTEXT/script-data，遇 HTML 破出标签即退出）；
/// - 完整支持 `<script>` 双重转义态（`<!-- <script>...</script> -->`）及 `<style>`/`<textarea>`/`<title>`/`<noscript>`/`<xmp>`/`<noembed>`/`<noframes>`/`<template>`；
/// - 定位首个 `<head>`（含 `<head/attr>`）之后注入；无 `<head>` 时注入至首个 `<html ...>` 结束位置之后（绝不插到 `<html>` 之前破坏属性）；
/// - 收集全文所有真实 `<meta http-equiv="refresh">` 标签字节区间以便剔除（支持字符引用解码）。
pub(super) fn scan_html(html: &str) -> HtmlScan {
    let b = html.as_bytes();
    let mut i = 0usize;
    let mut doctype_end: Option<usize> = None;
    let mut html_end: Option<usize> = None;
    let mut head_end: Option<usize> = None;
    let mut seen_body = false;
    let mut template_depth = 0usize;
    let mut foreign_stack: Vec<&'static [u8]> = Vec::new();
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
        // SVG/MathML 外部语境内的 `<![CDATA[...]]>` 需消费至 `]]>`，不能在首个 `>` 提前结束。
        if !foreign_stack.is_empty() && b[i..].starts_with(b"<![CDATA[") {
            i = match find_subslice(&b[i + 9..], b"]]>") {
                Some(rel) => i + 9 + rel + 3,
                None => b.len(),
            };
            continue;
        }
        if starts_with_ignore_ascii_case(&b[i..], b"<!doctype")
            && b.get(i + 9).is_none_or(|c| is_html_space(*c) || *c == b'>')
        {
            match find_simple_tag_end(b, i + 9) {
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
            match find_simple_tag_end(b, i + 2) {
                Some(end_gt) => {
                    i = end_gt + 1;
                    continue;
                }
                None => break,
            }
        }
        if b.get(i + 1) == Some(&b'/') {
            let name_start = i + 2;
            let name_end = scan_tag_name_end(b, name_start);
            // 闭合标签按 HTML5 不开启引号态，遇首个 `>` 即结束（防御 `</div ">` 吞噬后续标签）。
            let Some(end_gt) = find_simple_tag_end(b, name_end) else {
                break;
            };
            let close_name = &b[name_start..name_end];
            if is_tag_boundary(b.get(name_end).copied()) {
                if close_name.eq_ignore_ascii_case(b"template") {
                    template_depth = template_depth.saturating_sub(1);
                } else if !foreign_stack.is_empty()
                    && (close_name.eq_ignore_ascii_case(b"svg")
                        || close_name.eq_ignore_ascii_case(b"math"))
                    && let Some(pos) = foreign_stack
                        .iter()
                        .rposition(|&tag| close_name.eq_ignore_ascii_case(tag))
                {
                    foreign_stack.truncate(pos);
                }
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
        let Some(tag_end) = find_start_tag_end(b, name_end) else {
            break;
        };
        let tag_name = &b[name_start..name_end];
        let attrs = &b[name_end..tag_end];
        let boundary_ok = is_tag_boundary(b.get(name_end).copied());

        if boundary_ok && !foreign_stack.is_empty() && is_foreign_breakout_tag(tag_name, attrs) {
            foreign_stack.clear();
        }

        if boundary_ok && tag_name.eq_ignore_ascii_case(b"svg") {
            if !is_self_closing(attrs) {
                foreign_stack.push(b"svg");
            }
            i = tag_end + 1;
            continue;
        }
        if boundary_ok && tag_name.eq_ignore_ascii_case(b"math") {
            if !is_self_closing(attrs) {
                foreign_stack.push(b"math");
            }
            i = tag_end + 1;
            continue;
        }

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
            } else if tag_name.eq_ignore_ascii_case(b"meta") && meta_has_refresh_equiv(attrs) {
                strip_ranges.push(i..tag_end + 1);
            }
        }

        i = tag_end + 1;
        if !boundary_ok || !foreign_stack.is_empty() {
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
        return Some(find_simple_tag_end(b, end).map_or(b.len(), |gt| gt + 1));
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

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_simple_tag_end(bytes: &[u8], i: usize) -> Option<usize> {
    bytes[i..]
        .iter()
        .position(|&c| c == b'>')
        .map(|rel| i + rel)
}

fn is_self_closing(attrs: &[u8]) -> bool {
    trim_ascii_space(attrs).ends_with(b"/")
}

/// HTML5 §13.2.6.5：外部语境（SVG/MathML）中遇到这些标准 HTML 开始标签会强制破出外部语境。
fn is_foreign_breakout_tag(tag_name: &[u8], attrs: &[u8]) -> bool {
    const BREAKOUT_TAGS: &[&[u8]] = &[
        b"b",
        b"big",
        b"blockquote",
        b"body",
        b"br",
        b"center",
        b"code",
        b"dd",
        b"div",
        b"dl",
        b"dt",
        b"em",
        b"embed",
        b"h1",
        b"h2",
        b"h3",
        b"h4",
        b"h5",
        b"h6",
        b"head",
        b"hr",
        b"i",
        b"img",
        b"li",
        b"listing",
        b"menu",
        b"meta",
        b"nobr",
        b"ol",
        b"p",
        b"pre",
        b"ruby",
        b"s",
        b"small",
        b"span",
        b"strong",
        b"sub",
        b"sup",
        b"table",
        b"tt",
        b"u",
        b"ul",
        b"var",
    ];
    if BREAKOUT_TAGS
        .iter()
        .any(|&t| tag_name.eq_ignore_ascii_case(t))
    {
        return true;
    }
    tag_name.eq_ignore_ascii_case(b"font") && has_font_breakout_attr(attrs)
}

fn has_font_breakout_attr(attrs: &[u8]) -> bool {
    let mut found = false;
    visit_attrs(attrs, |name, _| {
        if name.eq_ignore_ascii_case(b"color")
            || name.eq_ignore_ascii_case(b"face")
            || name.eq_ignore_ascii_case(b"size")
        {
            found = true;
        }
    });
    found
}

/// 按 HTML5 属性状态机定位开始标签闭合 `>`：
/// 仅在 `=` + 可选空白后才开启单/双引号态；属性名或未加引号属性值中的 `"`/`'` 不开启引号态。
fn find_start_tag_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    #[derive(Clone, Copy)]
    enum State {
        BeforeAttrName,
        AttrName,
        AfterAttrName,
        BeforeAttrValue,
        QuotedValue(u8),
        UnquotedValue,
    }
    let mut state = State::BeforeAttrName;
    while i < bytes.len() {
        let c = bytes[i];
        match state {
            State::BeforeAttrName => {
                if c == b'>' {
                    return Some(i);
                } else if !is_html_space(c) && c != b'/' {
                    state = State::AttrName;
                }
            }
            State::AttrName => match c {
                b'>' => return Some(i),
                b'=' => state = State::BeforeAttrValue,
                b'/' => state = State::BeforeAttrName,
                _ if is_html_space(c) => state = State::AfterAttrName,
                _ => {}
            },
            State::AfterAttrName => match c {
                b'>' => return Some(i),
                b'=' => state = State::BeforeAttrValue,
                b'/' => state = State::BeforeAttrName,
                _ if !is_html_space(c) => state = State::AttrName,
                _ => {}
            },
            State::BeforeAttrValue => match c {
                b'>' => return Some(i),
                b'"' | b'\'' => state = State::QuotedValue(c),
                _ if !is_html_space(c) => state = State::UnquotedValue,
                _ => {}
            },
            State::QuotedValue(q) if c == q => state = State::BeforeAttrName,
            State::QuotedValue(_) => {}
            State::UnquotedValue => {
                if c == b'>' {
                    return Some(i);
                } else if is_html_space(c) {
                    state = State::BeforeAttrName;
                }
            }
        }
        i += 1;
    }
    None
}

/// 严格按 HTML 属性语法遍历属性键值对（单一属性解析真源）。
fn visit_attrs<'a>(attrs: &'a [u8], mut f: impl FnMut(&'a [u8], &'a [u8])) {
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
        f(name, value);
    }
}

/// 判断 `<meta ...>` 是否含 `http-equiv="refresh"`（比较前解码字符引用与空白实体）。
fn meta_has_refresh_equiv(attrs: &[u8]) -> bool {
    let mut matched = false;
    visit_attrs(attrs, |name, value| {
        if !matched && name.eq_ignore_ascii_case(b"http-equiv") {
            let decoded = decode_html_attr_refs(value);
            if decoded
                .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
                .eq_ignore_ascii_case("refresh")
            {
                matched = true;
            }
        }
    });
    matched
}

/// 解码 HTML 属性值中的十进制（`&#114;`）、十六进制（`&#x72;`）及空白类字符引用（含省略分号形式）。
fn decode_html_attr_refs(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] != b'&' {
            out.push(input[i] as char);
            i += 1;
            continue;
        }
        if let Some((ch, consumed)) = parse_html_char_ref(&input[i..]) {
            out.push(ch);
            i += consumed;
            continue;
        }
        out.push('&');
        i += 1;
    }
    out
}

fn parse_html_char_ref(slice: &[u8]) -> Option<(char, usize)> {
    if slice.starts_with(b"&#") {
        let (is_hex, mut idx) = if matches!(slice.get(2), Some(b'x' | b'X')) {
            (true, 3usize)
        } else {
            (false, 2usize)
        };
        let digits_start = idx;
        let mut val: u32 = 0;
        let radix: u32 = if is_hex { 16 } else { 10 };
        while idx < slice.len() {
            let d = if is_hex {
                (slice[idx] as char).to_digit(16)
            } else {
                (slice[idx] as char).to_digit(10)
            };
            let Some(digit) = d else { break };
            val = val.saturating_mul(radix).saturating_add(digit);
            idx += 1;
        }
        if idx == digits_start {
            return None;
        }
        if slice.get(idx) == Some(&b';') {
            idx += 1;
        }
        let ch = if val == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(val).unwrap_or('\u{FFFD}')
        };
        return Some((ch, idx));
    }
    if slice.starts_with(b"&Tab;") {
        return Some(('\t', 5));
    }
    if slice.starts_with(b"&NewLine;") {
        return Some(('\n', 9));
    }
    None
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
