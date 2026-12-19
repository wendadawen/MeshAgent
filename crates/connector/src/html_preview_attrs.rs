//! HTML5 属性遍历与字符引用解码辅助模块（供 `html_preview_lexer` 复用）。

use super::is_html_space;

/// 严格按 HTML 属性语法遍历属性键值对（单一属性解析真源，含无 `=` 布尔属性）。
pub(super) fn visit_attrs<'a>(attrs: &'a [u8], mut f: impl FnMut(&'a [u8], &'a [u8])) {
    let mut i = 0usize;
    while i < attrs.len() {
        while i < attrs.len() && (is_html_space(attrs[i]) || attrs[i] == b'/') {
            i += 1;
        }
        if i >= attrs.len() || attrs[i] == b'>' {
            break;
        }
        let name_start = i;
        // 与 HTML5 BeforeAttrName / find_start_tag_end 严格同构：首字节（含 `=`、`"`、`'`）强制作为属性名首字符。
        i += 1;
        while i < attrs.len() && !is_html_space(attrs[i]) && !matches!(attrs[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < attrs.len() && is_html_space(attrs[i]) {
            i += 1;
        }
        if i >= attrs.len() || attrs[i] != b'=' {
            if !name.is_empty() {
                f(name, b"");
            }
            continue;
        }
        i += 1;
        while i < attrs.len() && is_html_space(attrs[i]) {
            i += 1;
        }
        if i >= attrs.len() {
            if !name.is_empty() {
                f(name, b"");
            }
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
pub(super) fn meta_has_refresh_equiv(attrs: &[u8]) -> bool {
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
pub(super) fn decode_html_attr_refs(input: &[u8]) -> String {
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
