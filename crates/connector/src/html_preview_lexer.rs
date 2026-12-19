//! HTML5 极简词法扫描器：定位桥接脚本注入点并识别 `<meta http-equiv="refresh">` 自动跳转标签。

#[path = "html_preview_attrs.rs"]
mod attrs;

use std::ops::Range;

use attrs::{meta_has_refresh_equiv, visit_attrs};

pub(super) struct HtmlScan {
    pub(super) insert_at: usize,
    pub(super) strip_ranges: Vec<Range<usize>>,
}

#[derive(Clone, Copy)]
enum ForeignScope<'a> {
    Svg,
    Math,
    Integration(&'static [u8]),
    Html(&'a [u8]),
}

impl ForeignScope<'_> {
    fn is_foreign_content(self) -> bool {
        matches!(self, Self::Svg | Self::Math)
    }

    fn allows_cdata(self) -> bool {
        matches!(self, Self::Svg | Self::Math | Self::Integration(_))
    }

    fn matches_close(self, close_name: &[u8]) -> bool {
        match self {
            Self::Svg => close_name.eq_ignore_ascii_case(b"svg"),
            Self::Math => close_name.eq_ignore_ascii_case(b"math"),
            Self::Integration(tag) => close_name.eq_ignore_ascii_case(tag),
            Self::Html(tag) => close_name.eq_ignore_ascii_case(tag),
        }
    }
}

/// 单遍 HTML5 词法扫描：
/// - 正确跳过注释（`<!-->`/`<!--->`/`-->`/`--!>`）、假注释（`<!...>`、`<?...>`）与外部语境 `<![CDATA[...]]>`；
/// - 跟踪 `<svg>`/`<math>` 外部语境及 HTML/MathML 集成点（集成点内关闭 CDATA 并恢复 HTML `script`/RAWTEXT 扫描，外部语境遇破出标签即退出）；
/// - 完整支持 `<script>` 双重转义态（`<!-- <script>...</script> -->`）及 `<style>`/`<textarea>`/`<title>`/`<noscript>`/`<xmp>`/`<noembed>`/`<noframes>`/`<iframe>`/`<template>`；
/// - 定位首个 `<head>`（含 `<head/attr>`）之后注入；无 `<head>` 时注入至首个 `<html ...>` 结束位置之后（绝不插到 `<html>` 之前破坏属性）；
/// - 收集全文所有真实 `<meta http-equiv="refresh">` 标签字节区间以便剔除（支持字符引用解码）。
pub(super) fn scan_html(html: &str) -> HtmlScan {
    let b = html.as_bytes();
    let mut i = 0usize;
    let mut doctype_end: Option<usize> = None;
    let mut html_end: Option<usize> = None;
    let mut head_end: Option<usize> = None;
    let mut insert_locked = false;
    let mut template_depth = 0usize;
    let mut foreign_stack: Vec<ForeignScope<'_>> = Vec::new();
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
        let mut in_foreign_content = foreign_stack
            .last()
            .is_some_and(|scope| scope.is_foreign_content());
        let allows_cdata = foreign_stack
            .last()
            .is_some_and(|scope| scope.allows_cdata());
        // SVG/MathML 外部语境及集成点直接子级仍属外部命名空间，`<![CDATA[...]]>` 需消费至 `]]>`；
        // 进入集成点内非空洞 HTML 子元素或普通 HTML 语境后按假注释处理。
        if allows_cdata && b[i..].starts_with(b"<![CDATA[") {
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
        // HTML5 假注释态（`<!...>` 含普通 HTML/集成点语境下的 `<![CDATA[`，以及 `<?...>`）：不解析引号，遇首个 `>` 即结束。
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
                } else if let Some(pos) = foreign_stack
                    .iter()
                    .rposition(|scope| scope.matches_close(close_name))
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
        let Some((tag_end, self_closing)) = find_start_tag_end(b, name_end) else {
            break;
        };
        let tag_name = &b[name_start..name_end];
        let attrs = &b[name_end..tag_end];
        let boundary_ok = is_tag_boundary(b.get(name_end).copied());

        if boundary_ok && in_foreign_content && is_foreign_breakout_tag(tag_name, attrs) {
            while foreign_stack
                .last()
                .is_some_and(|scope| scope.is_foreign_content())
            {
                foreign_stack.pop();
            }
            in_foreign_content = false;
        }

        // 按 HTML5 before head 规则：遇除 html/head 外任意顶层开始标签即锁定注入点，确保桥接脚本早于首个可执行元素。
        if boundary_ok
            && template_depth == 0
            && foreign_stack.is_empty()
            && !tag_name.eq_ignore_ascii_case(b"html")
            && !tag_name.eq_ignore_ascii_case(b"head")
        {
            insert_locked = true;
        }

        if boundary_ok
            && let Some(scope) = foreign_stack.last().copied()
            && let Some(point) = integration_point_tag(scope, tag_name, attrs)
        {
            if !self_closing {
                foreign_stack.push(ForeignScope::Integration(point));
            }
            i = tag_end + 1;
            continue;
        }

        if boundary_ok && tag_name.eq_ignore_ascii_case(b"svg") {
            if !self_closing {
                foreign_stack.push(ForeignScope::Svg);
            }
            i = tag_end + 1;
            continue;
        }
        if boundary_ok && tag_name.eq_ignore_ascii_case(b"math") {
            if !self_closing {
                foreign_stack.push(ForeignScope::Math);
            }
            i = tag_end + 1;
            continue;
        }

        if boundary_ok && !in_foreign_content && tag_name.eq_ignore_ascii_case(b"template") {
            template_depth += 1;
            i = tag_end + 1;
            continue;
        }

        if boundary_ok && template_depth == 0 {
            if foreign_stack.is_empty() && !insert_locked {
                if tag_name.eq_ignore_ascii_case(b"html") && html_end.is_none() {
                    html_end = Some(tag_end + 1);
                } else if tag_name.eq_ignore_ascii_case(b"head") && head_end.is_none() {
                    head_end = Some(tag_end + 1);
                }
            }
            if !in_foreign_content
                && tag_name.eq_ignore_ascii_case(b"meta")
                && meta_has_refresh_equiv(attrs)
            {
                strip_ranges.push(i..tag_end + 1);
            }
        }

        i = tag_end + 1;
        if !boundary_ok || in_foreign_content {
            continue;
        }
        if tag_name.eq_ignore_ascii_case(b"script") {
            i = skip_script_raw_text(b, i);
        } else if is_raw_text_tag(tag_name) {
            i = skip_raw_text(b, i, tag_name);
        } else if !foreign_stack.is_empty() && !is_html_void_element(tag_name) {
            // 集成点内进入非空洞 HTML 子元素后，adjusted current node 变为 HTML 命名空间，关闭 CDATA。
            foreign_stack.push(ForeignScope::Html(tag_name));
        }
    }

    let insert_at = head_end.or(html_end).or(doctype_end).unwrap_or(0);
    HtmlScan {
        insert_at,
        strip_ranges,
    }
}

fn integration_point_tag(
    scope: ForeignScope<'_>,
    tag_name: &[u8],
    attrs: &[u8],
) -> Option<&'static [u8]> {
    let candidates: &[&[u8]] = match scope {
        ForeignScope::Svg => &[b"foreignobject", b"desc", b"title"],
        ForeignScope::Math => {
            if tag_name.eq_ignore_ascii_case(b"annotation-xml") && is_math_html_annotation(attrs) {
                return Some(b"annotation-xml");
            }
            &[b"mi", b"mo", b"mn", b"ms", b"mtext"]
        }
        ForeignScope::Integration(_) | ForeignScope::Html(_) => return None,
    };
    candidates
        .iter()
        .copied()
        .find(|&t| tag_name.eq_ignore_ascii_case(t))
}

fn is_math_html_annotation(attrs: &[u8]) -> bool {
    let mut matched = false;
    visit_attrs(attrs, |name, value| {
        if !matched && name.eq_ignore_ascii_case(b"encoding") {
            let decoded = attrs::decode_html_attr_refs(value);
            let trimmed = decoded.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'));
            if trimmed.eq_ignore_ascii_case("text/html")
                || trimmed.eq_ignore_ascii_case("application/xhtml+xml")
            {
                matched = true;
            }
        }
    });
    matched
}

fn is_html_void_element(tag_name: &[u8]) -> bool {
    const VOID_TAGS: &[&[u8]] = &[
        b"area", b"base", b"br", b"col", b"embed", b"hr", b"img", b"input", b"link", b"meta",
        b"param", b"source", b"track", b"wbr",
    ];
    VOID_TAGS.iter().any(|&t| tag_name.eq_ignore_ascii_case(t))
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
        || tag_name.eq_ignore_ascii_case(b"iframe")
}

/// HTML5 `<script>` 原始文本扫描（完整支持 `<!-- <script>...</script> -->` 双重转义态）。
fn skip_script_raw_text(b: &[u8], mut i: usize) -> usize {
    let mut escaped = false;
    let mut double_escaped = false;
    while i < b.len() {
        if !escaped {
            if b[i..].starts_with(b"<!--") {
                let mut j = i + 4;
                while b.get(j) == Some(&b'-') {
                    j += 1;
                }
                if b.get(j) == Some(&b'>') {
                    // `<!-->`、`<!--->` 等短结束形式保持 escaped = false。
                    i = j + 1;
                } else {
                    escaped = true;
                    i += 4;
                }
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
            } else if starts_with_ignore_ascii_case(&b[i..], b"</script")
                && is_tag_boundary(b.get(i + 8).copied())
            {
                // 双重转义态仅退回单层转义态，不调用 match_close_tag 避免吞掉 `</script -->` 中的 `-->`。
                double_escaped = false;
                i += 9;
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

/// 按 HTML5 属性状态机定位开始标签闭合 `>` 及是否为真实自闭合标签：
/// 仅在 `=` + 可选空白后才开启单/双引号态；仅当自闭合态 `/` 紧接 `>` 时返回 `self_closing = true`（未加引号值末尾 `/` 如 `<svg x=1/>` 不算自闭合）。
fn find_start_tag_end(bytes: &[u8], mut i: usize) -> Option<(usize, bool)> {
    #[derive(Clone, Copy)]
    enum State {
        BeforeAttrName,
        AttrName,
        AfterAttrName,
        BeforeAttrValue,
        QuotedValue(u8),
        UnquotedValue,
        SelfClosingStartTag,
    }
    let mut state = State::BeforeAttrName;
    while i < bytes.len() {
        let c = bytes[i];
        match state {
            State::BeforeAttrName => match c {
                b'>' => return Some((i, false)),
                b'/' => state = State::SelfClosingStartTag,
                _ if !is_html_space(c) => state = State::AttrName,
                _ => {}
            },
            State::AttrName => match c {
                b'>' => return Some((i, false)),
                b'=' => state = State::BeforeAttrValue,
                b'/' => state = State::SelfClosingStartTag,
                _ if is_html_space(c) => state = State::AfterAttrName,
                _ => {}
            },
            State::AfterAttrName => match c {
                b'>' => return Some((i, false)),
                b'=' => state = State::BeforeAttrValue,
                b'/' => state = State::SelfClosingStartTag,
                _ if !is_html_space(c) => state = State::AttrName,
                _ => {}
            },
            State::BeforeAttrValue => match c {
                b'>' => return Some((i, false)),
                b'"' | b'\'' => state = State::QuotedValue(c),
                _ if !is_html_space(c) => state = State::UnquotedValue,
                _ => {}
            },
            State::QuotedValue(q) if c == q => state = State::BeforeAttrName,
            State::QuotedValue(_) => {}
            State::UnquotedValue => {
                if c == b'>' {
                    return Some((i, false));
                } else if is_html_space(c) {
                    state = State::BeforeAttrName;
                }
            }
            State::SelfClosingStartTag => match c {
                b'>' => return Some((i, true)),
                b'/' => {}
                _ if is_html_space(c) => state = State::BeforeAttrName,
                _ => state = State::AttrName,
            },
        }
        i += 1;
    }
    None
}

fn starts_with_ignore_ascii_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
}
