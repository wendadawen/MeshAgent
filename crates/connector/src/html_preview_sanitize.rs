//! HTML 预览 `<meta http-equiv="refresh">` 线性词法剥离器。
//!
//! 严格按 ASCII 字节/码点匹配（严禁整串 `.to_lowercase()`，免疫 U+0130 `İ` 偏移漂移），
//! 对齐 HTML5 §13.2.5.8 标签名终止、注释与 bogus 注释、RAWTEXT/RCDATA、`<script>` 双重转义状态机
//! 及 `<svg>`/`<math>` 外来内容栈，防止预览文档通过刷新元标签吊销 `MessagePort` 或制造 IPC 风暴。

use super::{find_comment_end, is_html_ws};
#[path = "html_preview_sanitize_lexer.rs"]
mod lexer;

use lexer::{FOREIGN_TAG_COUNT, ForeignTag, HTML_SPECIAL_COUNT, HTML_SPECIAL_P_ID};

enum Segment {
    Foreign {
        frames: Vec<ForeignTag>,
        counts: [u32; FOREIGN_TAG_COUNT],
    },
    HtmlSpecial {
        frames: Vec<u8>,
        counts: Box<[u32; HTML_SPECIAL_COUNT]>,
    },
}

/// 分段跟踪外来内容与集成点内 HTML `special` 嵌套：
/// - 3a：无 HTML `special` 阻断时，外层 `</svg>`/`</math>` 穿透弹出同段集成点；
/// - 3b：无 HTML `special` 阻断时，遇 `</foreignObject>` 等可向上弹出内层外来元素至对应集成点；
/// - 3c：集成点内未闭合 HTML `special` 开启新段，阻断外层集成点与外来元素闭合。
///
/// 每段维护独立频次计数，失配 O(1) 返回，弹出均摊 O(1)，整体严格 O(N)。
#[derive(Default)]
struct ForeignStack {
    segments: Vec<Segment>,
    integration_count: usize,
}

impl ForeignStack {
    fn in_foreign(&self) -> bool {
        matches!(
            self.segments.last(),
            Some(Segment::Foreign { frames, .. })
                if matches!(frames.last(), Some(ForeignTag::Svg | ForeignTag::Math))
        )
    }

    fn top_foreign(&self) -> Option<ForeignTag> {
        match self.segments.last() {
            Some(Segment::Foreign { frames, .. }) => frames.last().copied(),
            _ => None,
        }
    }

    fn push_foreign(&mut self, tag: ForeignTag) {
        if tag.is_integration() {
            self.integration_count += 1;
        }
        if let Some(Segment::Foreign { frames, counts }) = self.segments.last_mut() {
            frames.push(tag);
            counts[tag as usize] = counts[tag as usize].saturating_add(1);
            return;
        }
        let mut counts = [0u32; FOREIGN_TAG_COUNT];
        counts[tag as usize] = 1;
        self.segments.push(Segment::Foreign {
            frames: vec![tag],
            counts,
        });
    }

    fn push_html_special(&mut self, id: u8) {
        if self.integration_count == 0 {
            return;
        }
        if let Some(Segment::HtmlSpecial { frames, counts }) = self.segments.last_mut() {
            if id == HTML_SPECIAL_P_ID && frames.last() == Some(&id) {
                return;
            }
            frames.push(id);
            counts[id as usize] = counts[id as usize].saturating_add(1);
            return;
        }
        let mut counts = Box::new([0u32; HTML_SPECIAL_COUNT]);
        counts[id as usize] = 1;
        self.segments.push(Segment::HtmlSpecial {
            frames: vec![id],
            counts,
        });
    }

    fn breakout(&mut self) {
        if let Some(Segment::Foreign { frames, counts }) = self.segments.last_mut() {
            while matches!(frames.last(), Some(ForeignTag::Svg | ForeignTag::Math)) {
                if let Some(tag) = frames.pop() {
                    counts[tag as usize] = counts[tag as usize].saturating_sub(1);
                }
            }
            if frames.is_empty() {
                self.segments.pop();
            }
        }
    }

    fn pop_end_tag(&mut self, name: &[u8]) {
        match self.segments.last_mut() {
            Some(Segment::Foreign { frames, counts }) => {
                let Some(target) = lexer::foreign_tag_from_name(name) else {
                    return;
                };
                if counts[target as usize] == 0 {
                    return;
                }
                while let Some(frame) = frames.pop() {
                    counts[frame as usize] = counts[frame as usize].saturating_sub(1);
                    if frame.is_integration() {
                        self.integration_count = self.integration_count.saturating_sub(1);
                    }
                    if frame == target {
                        break;
                    }
                }
                if frames.is_empty() {
                    self.segments.pop();
                }
            }
            Some(Segment::HtmlSpecial { frames, counts }) => {
                let Some(target) = lexer::html_special_tag_id(name) else {
                    return;
                };
                if counts[target as usize] == 0 {
                    return;
                }
                while let Some(frame_id) = frames.pop() {
                    counts[frame_id as usize] = counts[frame_id as usize].saturating_sub(1);
                    if frame_id == target {
                        break;
                    }
                }
                if frames.is_empty() {
                    self.segments.pop();
                }
            }
            None => {}
        }
    }
}

struct ParsedOpenTag<'a> {
    name: &'a [u8],
    end: usize,
    self_closing: bool,
    is_meta_refresh: bool,
    is_font_breakout: bool,
    is_math_html_encoding: bool,
}

/// 单遍线性剥离全部真实 HTML `<meta http-equiv="refresh">` 标签，其余内容原样保留。
pub(super) fn strip_meta_refresh(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out: Option<String> = None;
    let mut cursor = 0usize;
    let mut i = 0usize;
    let mut foreign = ForeignStack::default();

    while i < bytes.len() {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };
        let lt = i + rel_lt;
        if bytes[lt..].starts_with(b"<!--") {
            i = skip_comment_body(bytes, lt + 4);
            continue;
        }
        if foreign.in_foreign() && bytes[lt..].starts_with(b"<![CDATA[") {
            i = skip_cdata(bytes, lt + 9);
            continue;
        }
        if bytes[lt..].starts_with(b"<?") || bytes[lt..].starts_with(b"<!") {
            i = skip_to_gt(bytes, lt + 2);
            continue;
        }
        if bytes[lt..].starts_with(b"</") {
            let Some(after) = bytes.get(lt + 2).copied() else {
                break;
            };
            if after == b'>' {
                i = lt + 3;
                continue;
            }
            if !after.is_ascii_alphabetic() {
                i = skip_to_gt(bytes, lt + 2);
                continue;
            }
            let name_end = scan_tag_name_end(bytes, lt + 2);
            let Some((end, _)) = scan_tag_attrs(bytes, name_end, |_, _| {}) else {
                break;
            };
            let close_name = &bytes[lt + 2..name_end];
            if foreign.in_foreign()
                && (close_name.eq_ignore_ascii_case(b"br") || close_name.eq_ignore_ascii_case(b"p"))
            {
                foreign.breakout();
            } else {
                foreign.pop_end_tag(close_name);
            }
            i = end;
            continue;
        }
        let Some(after) = bytes.get(lt + 1).copied() else {
            break;
        };
        if !after.is_ascii_alphabetic() {
            i = lt + 1;
            continue;
        }
        let Some(tag) = parse_open_tag(bytes, lt) else {
            break;
        };
        if foreign.in_foreign() {
            handle_foreign_open_tag(&mut foreign, &tag, &mut out, html, &mut cursor, lt);
            i = tag.end;
            continue;
        }
        if tag.is_meta_refresh {
            append_kept(&mut out, html, cursor, lt);
            cursor = tag.end;
            i = tag.end;
            continue;
        }
        if tag.name.eq_ignore_ascii_case(b"plaintext") {
            break;
        }
        if tag.name.eq_ignore_ascii_case(b"script") {
            i = lexer::skip_script_data(bytes, tag.end);
            continue;
        }
        if lexer::is_rawtext_or_rcdata(tag.name) {
            i = lexer::skip_rawtext_or_rcdata(bytes, tag.end, tag.name);
            continue;
        }
        if tag.name.eq_ignore_ascii_case(b"svg") {
            if !tag.self_closing {
                foreign.push_foreign(ForeignTag::Svg);
            }
        } else if tag.name.eq_ignore_ascii_case(b"math") {
            if !tag.self_closing {
                foreign.push_foreign(ForeignTag::Math);
            }
        } else if let Some(id) = lexer::html_special_tag_id(tag.name) {
            foreign.push_html_special(id);
        }
        i = tag.end;
    }

    match out {
        None => html.to_owned(),
        Some(mut buf) => {
            if let Some(tail) = html.get(cursor..) {
                buf.push_str(tail);
            }
            buf
        }
    }
}

fn handle_foreign_open_tag(
    foreign: &mut ForeignStack,
    tag: &ParsedOpenTag<'_>,
    out: &mut Option<String>,
    html: &str,
    cursor: &mut usize,
    lt: usize,
) {
    if tag.is_meta_refresh {
        append_kept(out, html, *cursor, lt);
        *cursor = tag.end;
        foreign.breakout();
        return;
    }
    if lexer::is_html_breakout_tag(tag.name, tag.is_font_breakout) {
        foreign.breakout();
        if let Some(id) = lexer::html_special_tag_id(tag.name) {
            foreign.push_html_special(id);
        }
        return;
    }
    if tag.self_closing {
        return;
    }
    let next = match foreign.top_foreign() {
        Some(ForeignTag::Svg) => lexer::svg_integration_tag(tag.name),
        Some(ForeignTag::Math) => lexer::math_integration_tag(tag.name, tag.is_math_html_encoding),
        _ => None,
    };
    if let Some(int_tag) = next {
        foreign.push_foreign(int_tag);
    } else if tag.name.eq_ignore_ascii_case(b"svg") {
        foreign.push_foreign(ForeignTag::Svg);
    } else if tag.name.eq_ignore_ascii_case(b"math") {
        foreign.push_foreign(ForeignTag::Math);
    }
}

fn append_kept(out: &mut Option<String>, html: &str, start: usize, end: usize) {
    let buf = out.get_or_insert_with(|| String::with_capacity(html.len()));
    if let Some(slice) = html.get(start..end) {
        buf.push_str(slice);
    }
}

fn skip_to_gt(bytes: &[u8], start: usize) -> usize {
    bytes
        .get(start..)
        .and_then(|rest| rest.iter().position(|&b| b == b'>'))
        .map_or(bytes.len(), |rel| start + rel + 1)
}

fn skip_cdata(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i + 2 < bytes.len() {
        if bytes[i..].starts_with(b"]]>") {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_comment_body(bytes: &[u8], body: usize) -> usize {
    let Some(rest) = bytes.get(body..) else {
        return bytes.len();
    };
    if rest.starts_with(b">") {
        body + 1
    } else if rest.starts_with(b"->") {
        body + 2
    } else {
        find_comment_end(bytes, body).unwrap_or(bytes.len())
    }
}

/// HTML5 §13.2.5.8：标签名仅在 ASCII 空白、`/`、`>` 或 EOF 处结束，绝不在 `.`/`!`/`$` 等字符处截断。
fn scan_tag_name_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && !is_html_ws(bytes[i]) && !matches!(bytes[i], b'/' | b'>') {
        i += 1;
    }
    i
}

fn parse_open_tag<'a>(bytes: &'a [u8], start: usize) -> Option<ParsedOpenTag<'a>> {
    let name_end = scan_tag_name_end(bytes, start + 1);
    if name_end >= bytes.len() {
        return None;
    }
    let name = &bytes[start + 1..name_end];
    let check_meta = name.eq_ignore_ascii_case(b"meta");
    let check_font = name.eq_ignore_ascii_case(b"font");
    let check_annotation = name.eq_ignore_ascii_case(b"annotation-xml");
    let mut is_meta_refresh = false;
    let mut is_font_breakout = false;
    let mut is_math_html_encoding = false;
    let mut seen_encoding = false;

    let (end, self_closing) = scan_tag_attrs(bytes, name_end, |attr_name, attr_val| {
        if check_meta
            && attr_name.eq_ignore_ascii_case(b"http-equiv")
            && lexer::attr_value_matches_ascii_ci(attr_val, b"refresh", true)
        {
            is_meta_refresh = true;
        } else if check_font
            && (attr_name.eq_ignore_ascii_case(b"color")
                || attr_name.eq_ignore_ascii_case(b"face")
                || attr_name.eq_ignore_ascii_case(b"size"))
        {
            is_font_breakout = true;
        } else if check_annotation && attr_name.eq_ignore_ascii_case(b"encoding") && !seen_encoding
        {
            // HTML5 §13.2.5.33 / §13.2.6.5：仅首个 `encoding` 生效，且不做首尾空白裁剪。
            seen_encoding = true;
            is_math_html_encoding =
                lexer::attr_value_matches_ascii_ci(attr_val, b"text/html", false)
                    || lexer::attr_value_matches_ascii_ci(
                        attr_val,
                        b"application/xhtml+xml",
                        false,
                    );
        }
    })?;

    Some(ParsedOpenTag {
        name,
        end,
        self_closing,
        is_meta_refresh,
        is_font_breakout,
        is_math_html_encoding,
    })
}

/// 统一 HTML5 起始/闭合标签属性状态机，返回 `(标签结束偏移, 是否自闭合)`；未闭合返回 `None`。
pub(super) fn scan_tag_attrs<'a>(
    bytes: &'a [u8],
    mut i: usize,
    mut on_attr: impl FnMut(&'a [u8], &'a [u8]),
) -> Option<(usize, bool)> {
    while i < bytes.len() {
        while i < bytes.len() && is_html_ws(bytes[i]) {
            i += 1;
        }
        match *bytes.get(i)? {
            b'>' => return Some((i + 1, false)),
            b'/' => {
                i += 1;
                if bytes.get(i) == Some(&b'>') {
                    return Some((i + 1, true));
                }
                continue;
            }
            _ => {}
        }
        let attr_name_start = i;
        if bytes[i] == b'=' {
            i += 1;
        }
        while i < bytes.len() && !is_html_ws(bytes[i]) && !matches!(bytes[i], b'=' | b'/' | b'>') {
            i += 1;
        }
        let attr_name = &bytes[attr_name_start..i];
        while i < bytes.len() && is_html_ws(bytes[i]) {
            i += 1;
        }
        let mut attr_val: &[u8] = &[];
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && is_html_ws(bytes[i]) {
                i += 1;
            }
            match *bytes.get(i)? {
                b'>' => {
                    on_attr(attr_name, attr_val);
                    return Some((i + 1, false));
                }
                q @ (b'"' | b'\'') => {
                    i += 1;
                    let val_start = i;
                    while i < bytes.len() && bytes[i] != q {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return None;
                    }
                    attr_val = &bytes[val_start..i];
                    i += 1;
                }
                _ => {
                    let val_start = i;
                    while i < bytes.len() && !is_html_ws(bytes[i]) && bytes[i] != b'>' {
                        i += 1;
                    }
                    attr_val = &bytes[val_start..i];
                }
            }
        }
        on_attr(attr_name, attr_val);
    }
    None
}

#[cfg(test)]
#[path = "html_preview_sanitize_tests.rs"]
mod tests;
