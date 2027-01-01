//! HTML 预览清洗器底层状态机：RAWTEXT/RCDATA、`<script>` 双重转义、外来内容表与字符引用解码。

use super::scan_tag_attrs;
use crate::html_preview::{is_html_ws, matches_tag_name_at};

const RAWTEXT_RCDATA_TAGS: [&[u8]; 8] = [
    b"style",
    b"textarea",
    b"title",
    b"xmp",
    b"iframe",
    b"noembed",
    b"noframes",
    b"noscript",
];

pub(super) const FOREIGN_TAG_COUNT: usize = 13;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ForeignTag {
    Svg = 0,
    Math = 1,
    Mglyph = 2,
    Malignmark = 3,
    ForeignObject = 4,
    Desc = 5,
    Title = 6,
    Mi = 7,
    Mo = 8,
    Mn = 9,
    Ms = 10,
    Mtext = 11,
    AnnotationXml = 12,
}

impl ForeignTag {
    pub(super) fn is_foreign_content(self) -> bool {
        matches!(
            self,
            Self::Svg | Self::Math | Self::Mglyph | Self::Malignmark
        )
    }

    pub(super) fn is_math_foreign(self) -> bool {
        matches!(self, Self::Math | Self::Mglyph | Self::Malignmark)
    }

    pub(super) fn is_integration(self) -> bool {
        !self.is_foreign_content()
    }

    pub(super) fn is_math_text_integration(self) -> bool {
        matches!(
            self,
            Self::Mi | Self::Mo | Self::Mn | Self::Ms | Self::Mtext
        )
    }
}

/// 集成点内常见 HTML5 `special` 非空元素表（排除 void 与 RAWTEXT/RCDATA 标签）。
const HTML_SPECIAL_TAGS: [&[u8]; 48] = [
    b"address",
    b"article",
    b"aside",
    b"blockquote",
    b"caption",
    b"center",
    b"colgroup",
    b"dd",
    b"details",
    b"dialog",
    b"dir",
    b"div",
    b"dl",
    b"dt",
    b"fieldset",
    b"figcaption",
    b"figure",
    b"footer",
    b"form",
    b"h1",
    b"h2",
    b"h3",
    b"h4",
    b"h5",
    b"h6",
    b"header",
    b"hgroup",
    b"li",
    b"listing",
    b"main",
    b"marquee",
    b"menu",
    b"nav",
    b"object",
    b"ol",
    b"p",
    b"pre",
    b"search",
    b"section",
    b"summary",
    b"table",
    b"tbody",
    b"td",
    b"tfoot",
    b"th",
    b"thead",
    b"tr",
    b"ul",
];

pub(super) const HTML_SPECIAL_COUNT: usize = HTML_SPECIAL_TAGS.len();
pub(super) const HTML_SPECIAL_P_ID: u8 = 35;

#[derive(Clone, Copy)]
enum ScriptState {
    Data,
    EscapeStart,
    EscapeStartDash,
    Escaped,
    EscapedDash,
    EscapedDashDash,
    EscapedLessThan,
    DoubleEscaped,
    DoubleEscapedDash,
    DoubleEscapedDashDash,
    DoubleEscapedLessThan,
}

pub(super) fn is_rawtext_or_rcdata(name: &[u8]) -> bool {
    RAWTEXT_RCDATA_TAGS
        .iter()
        .any(|tag| name.eq_ignore_ascii_case(tag))
}

pub(super) fn foreign_tag_from_name(name: &[u8]) -> Option<ForeignTag> {
    if name.eq_ignore_ascii_case(b"svg") {
        Some(ForeignTag::Svg)
    } else if name.eq_ignore_ascii_case(b"math") {
        Some(ForeignTag::Math)
    } else if name.eq_ignore_ascii_case(b"mglyph") {
        Some(ForeignTag::Mglyph)
    } else if name.eq_ignore_ascii_case(b"malignmark") {
        Some(ForeignTag::Malignmark)
    } else if name.eq_ignore_ascii_case(b"foreignobject") {
        Some(ForeignTag::ForeignObject)
    } else if name.eq_ignore_ascii_case(b"desc") {
        Some(ForeignTag::Desc)
    } else if name.eq_ignore_ascii_case(b"title") {
        Some(ForeignTag::Title)
    } else if name.eq_ignore_ascii_case(b"mi") {
        Some(ForeignTag::Mi)
    } else if name.eq_ignore_ascii_case(b"mo") {
        Some(ForeignTag::Mo)
    } else if name.eq_ignore_ascii_case(b"mn") {
        Some(ForeignTag::Mn)
    } else if name.eq_ignore_ascii_case(b"ms") {
        Some(ForeignTag::Ms)
    } else if name.eq_ignore_ascii_case(b"mtext") {
        Some(ForeignTag::Mtext)
    } else if name.eq_ignore_ascii_case(b"annotation-xml") {
        Some(ForeignTag::AnnotationXml)
    } else {
        None
    }
}

pub(super) fn math_text_foreign_child(name: &[u8]) -> Option<ForeignTag> {
    if name.eq_ignore_ascii_case(b"mglyph") {
        Some(ForeignTag::Mglyph)
    } else if name.eq_ignore_ascii_case(b"malignmark") {
        Some(ForeignTag::Malignmark)
    } else {
        None
    }
}

pub(super) fn svg_integration_tag(name: &[u8]) -> Option<ForeignTag> {
    if name.eq_ignore_ascii_case(b"foreignobject") {
        Some(ForeignTag::ForeignObject)
    } else if name.eq_ignore_ascii_case(b"desc") {
        Some(ForeignTag::Desc)
    } else if name.eq_ignore_ascii_case(b"title") {
        Some(ForeignTag::Title)
    } else {
        None
    }
}

pub(super) fn math_integration_tag(name: &[u8], is_html_encoding: bool) -> Option<ForeignTag> {
    if name.eq_ignore_ascii_case(b"mi") {
        Some(ForeignTag::Mi)
    } else if name.eq_ignore_ascii_case(b"mo") {
        Some(ForeignTag::Mo)
    } else if name.eq_ignore_ascii_case(b"mn") {
        Some(ForeignTag::Mn)
    } else if name.eq_ignore_ascii_case(b"ms") {
        Some(ForeignTag::Ms)
    } else if name.eq_ignore_ascii_case(b"mtext") {
        Some(ForeignTag::Mtext)
    } else if is_html_encoding && name.eq_ignore_ascii_case(b"annotation-xml") {
        Some(ForeignTag::AnnotationXml)
    } else {
        None
    }
}

pub(super) fn html_special_tag_id(name: &[u8]) -> Option<u8> {
    if name.is_empty() || name.len() > 10 {
        return None;
    }
    let mut lower = [0u8; 10];
    for (dst, &src) in lower.iter_mut().zip(name.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    let idx = HTML_SPECIAL_TAGS
        .binary_search(&&lower[..name.len()])
        .ok()?;
    u8::try_from(idx).ok()
}

/// HTML5 §13.2.6.5 外来内容 HTML breakout 标签判定。
pub(super) fn is_html_breakout_tag(name: &[u8], is_font_breakout: bool) -> bool {
    if name.is_empty() || name.len() > 10 {
        return false;
    }
    let mut lower = [0u8; 10];
    for (dst, &src) in lower.iter_mut().zip(name.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    match &lower[..name.len()] {
        b"b" | b"big" | b"blockquote" | b"body" | b"br" | b"center" | b"code" | b"dd" | b"div"
        | b"dl" | b"dt" | b"em" | b"embed" | b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6"
        | b"head" | b"hr" | b"i" | b"img" | b"li" | b"listing" | b"menu" | b"meta" | b"nobr"
        | b"ol" | b"p" | b"pre" | b"ruby" | b"s" | b"small" | b"span" | b"strong" | b"sub"
        | b"sup" | b"table" | b"tt" | b"u" | b"ul" | b"var" => true,
        b"font" => is_font_breakout,
        _ => false,
    }
}

pub(super) fn skip_rawtext_or_rcdata(bytes: &[u8], start: usize, tag: &[u8]) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
            return bytes.len();
        };
        let lt = i + rel_lt;
        let name_pos = lt + 2;
        if bytes[lt..].starts_with(b"</") && matches_tag_name_at(bytes, name_pos, tag) {
            return scan_tag_attrs(bytes, name_pos + tag.len(), |_, _| {})
                .map_or(bytes.len(), |(end, _)| end);
        }
        i = lt + 1;
    }
    bytes.len()
}

fn match_script_tag_boundary(bytes: &[u8], pos: usize) -> bool {
    matches_tag_name_at(bytes, pos, b"script")
}

/// HTML5 §13.2.5.15–30 `<script>` 线性 escaped / double-escaped 状态机。
pub(super) fn skip_script_data(bytes: &[u8], start: usize) -> usize {
    let mut state = ScriptState::Data;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match state {
            ScriptState::Data => {
                if b == b'<' && bytes[i..].starts_with(b"<!") {
                    state = ScriptState::EscapeStart;
                    i += 2;
                } else if b == b'<'
                    && bytes[i..].starts_with(b"</")
                    && match_script_tag_boundary(bytes, i + 2)
                {
                    return scan_tag_attrs(bytes, i + 8, |_, _| {})
                        .map_or(bytes.len(), |(end, _)| end);
                } else {
                    i += 1;
                }
            }
            ScriptState::EscapeStart => {
                if b == b'-' {
                    state = ScriptState::EscapeStartDash;
                    i += 1;
                } else {
                    state = ScriptState::Data;
                }
            }
            ScriptState::EscapeStartDash => {
                if b == b'-' {
                    state = ScriptState::EscapedDashDash;
                    i += 1;
                } else {
                    state = ScriptState::Data;
                }
            }
            ScriptState::Escaped => {
                state = match b {
                    b'-' => ScriptState::EscapedDash,
                    b'<' => ScriptState::EscapedLessThan,
                    _ => ScriptState::Escaped,
                };
                i += 1;
            }
            ScriptState::EscapedDash => {
                state = match b {
                    b'-' => ScriptState::EscapedDashDash,
                    b'<' => ScriptState::EscapedLessThan,
                    _ => ScriptState::Escaped,
                };
                i += 1;
            }
            ScriptState::EscapedDashDash => {
                state = match b {
                    b'-' => ScriptState::EscapedDashDash,
                    b'<' => ScriptState::EscapedLessThan,
                    b'>' => ScriptState::Data,
                    _ => ScriptState::Escaped,
                };
                i += 1;
            }
            ScriptState::EscapedLessThan => {
                if b == b'/' {
                    if match_script_tag_boundary(bytes, i + 1) {
                        return scan_tag_attrs(bytes, i + 7, |_, _| {})
                            .map_or(bytes.len(), |(end, _)| end);
                    }
                    state = ScriptState::Escaped;
                    i += 1;
                } else if b.is_ascii_alphabetic() {
                    if match_script_tag_boundary(bytes, i) {
                        state = ScriptState::DoubleEscaped;
                        i += 6;
                    } else {
                        state = ScriptState::Escaped;
                        i += 1;
                    }
                } else {
                    state = ScriptState::Escaped;
                }
            }
            ScriptState::DoubleEscaped => {
                state = match b {
                    b'-' => ScriptState::DoubleEscapedDash,
                    b'<' => ScriptState::DoubleEscapedLessThan,
                    _ => ScriptState::DoubleEscaped,
                };
                i += 1;
            }
            ScriptState::DoubleEscapedDash => {
                state = match b {
                    b'-' => ScriptState::DoubleEscapedDashDash,
                    b'<' => ScriptState::DoubleEscapedLessThan,
                    _ => ScriptState::DoubleEscaped,
                };
                i += 1;
            }
            ScriptState::DoubleEscapedDashDash => {
                state = match b {
                    b'-' => ScriptState::DoubleEscapedDashDash,
                    b'<' => ScriptState::DoubleEscapedLessThan,
                    b'>' => ScriptState::Escaped,
                    _ => ScriptState::DoubleEscaped,
                };
                i += 1;
            }
            ScriptState::DoubleEscapedLessThan => {
                if b == b'/' {
                    if match_script_tag_boundary(bytes, i + 1) {
                        state = ScriptState::Escaped;
                        i += 7;
                    } else {
                        state = ScriptState::DoubleEscaped;
                        i += 1;
                    }
                } else {
                    state = ScriptState::DoubleEscaped;
                }
            }
        }
    }
    bytes.len()
}

fn trim_html_ws(raw: &[u8]) -> &[u8] {
    let mut s = 0usize;
    let mut e = raw.len();
    while s < e && is_html_ws(raw[s]) {
        s += 1;
    }
    while e > s && is_html_ws(raw[e - 1]) {
        e -= 1;
    }
    &raw[s..e]
}

pub(super) fn attr_value_matches_ascii_ci(raw: &[u8], expected_lower: &[u8], trim: bool) -> bool {
    if !raw.contains(&b'&') {
        let slice = if trim { trim_html_ws(raw) } else { raw };
        return slice.eq_ignore_ascii_case(expected_lower);
    }
    let decoded = decode_html_char_refs(raw);
    let slice = if trim {
        trim_html_ws(decoded.as_bytes())
    } else {
        decoded.as_bytes()
    };
    slice.eq_ignore_ascii_case(expected_lower)
}

fn decode_html_char_refs(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'&' {
            let start = i;
            while i < raw.len() && raw[i] != b'&' {
                i += 1;
            }
            if let Ok(s) = std::str::from_utf8(&raw[start..i]) {
                out.push_str(s);
            } else {
                out.push_str(&String::from_utf8_lossy(&raw[start..i]));
            }
            continue;
        }
        if let Some((ch, next)) = try_decode_char_ref(raw, i) {
            out.push(ch);
            i = next;
        } else {
            out.push('&');
            i += 1;
        }
    }
    out
}

fn try_decode_char_ref(raw: &[u8], start: usize) -> Option<(char, usize)> {
    let mut i = start + 1;
    let first = *raw.get(i)?;
    if first == b'#' {
        i += 1;
        let is_hex = matches!(*raw.get(i)?, b'x' | b'X');
        let digits_start = if is_hex { i + 1 } else { i };
        i = digits_start;
        let mut cp: u32 = 0;
        if is_hex {
            while i < raw.len()
                && let Some(v) = hex_digit(raw[i])
            {
                cp = if cp < 0x11_0000 {
                    (cp << 4) | u32::from(v)
                } else {
                    0x11_0000
                };
                i += 1;
            }
        } else {
            while i < raw.len() && raw[i].is_ascii_digit() {
                cp = if cp < 0x11_0000 {
                    cp * 10 + u32::from(raw[i] - b'0')
                } else {
                    0x11_0000
                };
                i += 1;
            }
        }
        if i == digits_start {
            return None;
        }
        if raw.get(i) == Some(&b';') {
            i += 1;
        }
        return Some((codepoint_to_char(cp), i));
    }
    let name_start = i;
    while i < raw.len() && raw[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i > name_start && raw.get(i) == Some(&b';') {
        return Some((lookup_named_entity(&raw[name_start..i])?, i + 1));
    }
    None
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn codepoint_to_char(cp: u32) -> char {
    if cp == 0 || cp > 0x10_FFFF || (0xD800..=0xDFFF).contains(&cp) {
        '\u{FFFD}'
    } else {
        char::from_u32(cp).unwrap_or('\u{FFFD}')
    }
}

/// HTML5 命名字符引用严格区分大小写（仅认 `&Tab;` / `&NewLine;`，绝不将 `&tab;` 解码为空白）。
fn lookup_named_entity(name: &[u8]) -> Option<char> {
    match name {
        b"Tab" => Some('\t'),
        b"NewLine" => Some('\n'),
        b"nbsp" => Some('\u{00A0}'),
        b"amp" | b"AMP" => Some('&'),
        b"lt" | b"LT" => Some('<'),
        b"gt" | b"GT" => Some('>'),
        b"quot" | b"QUOT" => Some('"'),
        b"apos" => Some('\''),
        b"colon" => Some(':'),
        b"semi" => Some(';'),
        b"sol" => Some('/'),
        b"bsol" => Some('\\'),
        b"period" => Some('.'),
        b"comma" => Some(','),
        b"hyphen" | b"dash" | b"minus" => Some('-'),
        b"equals" => Some('='),
        b"lpar" => Some('('),
        b"rpar" => Some(')'),
        _ => None,
    }
}
