//! 零分配轻量 `.gitignore` 通配符匹配：支持 `*`、`?`、字符类 `[a-z]`/`[!0-9]`/`[^0-9]` 及 `\` 转义。

#[inline]
fn has_glob_meta(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
}

/// 匹配 `.gitignore` 单段通配符模式（字面首尾字节 O(1) 剪枝 + 单 `*` 零分配字节快路径）。
pub(super) fn glob_match(pattern: &str, text: &str) -> bool {
    let pb = pattern.as_bytes();
    let tb = text.as_bytes();
    if pb.is_empty() {
        return tb.is_empty();
    }
    if !matches!(pb[0], b'*' | b'?' | b'[' | b'\\') && tb.first() != Some(&pb[0]) {
        return false;
    }
    if let Some(&last) = pb.last()
        && !matches!(last, b'*' | b'?' | b']' | b'\\')
        && tb.last() != Some(&last)
    {
        return false;
    }
    let Some(first_meta) = pb
        .iter()
        .position(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
    else {
        return pb == tb;
    };
    if pb[first_meta] == b'*' && !has_glob_meta(&pb[first_meta + 1..]) {
        let prefix = &pb[..first_meta];
        let suffix = &pb[first_meta + 1..];
        return tb.len() >= prefix.len() + suffix.len()
            && tb.starts_with(prefix)
            && tb.ends_with(suffix);
    }
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    if pattern.is_ascii() && text.is_ascii() {
        while ti < tb.len() {
            if pi < pb.len() && pb[pi] == b'*' {
                star_p = Some(pi);
                star_t = ti;
                pi += 1;
            } else if pi < pb.len()
                && let Some((matched, next_pi)) = match_single_ascii(pb, pi, tb[ti])
                && matched
            {
                pi = next_pi;
                ti += 1;
            } else if let Some(sp) = star_p {
                pi = sp + 1;
                star_t += 1;
                ti = star_t;
            } else {
                return false;
            }
        }
        while pi < pb.len() && pb[pi] == b'*' {
            pi += 1;
        }
        return pi == pb.len();
    }
    glob_match_unicode(pattern, text)
}

fn match_single_ascii(pb: &[u8], pi: usize, ch: u8) -> Option<(bool, usize)> {
    match pb[pi] {
        b'?' => Some((true, pi + 1)),
        b'\\' => {
            if pi + 1 < pb.len() {
                Some((pb[pi + 1] == ch, pi + 2))
            } else {
                Some((ch == b'\\', pi + 1))
            }
        }
        b'[' => match_char_class_bytes(pb, pi, ch),
        lit => Some((lit == ch, pi + 1)),
    }
}

fn match_char_class_bytes(pb: &[u8], start: usize, ch: u8) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= pb.len() {
        return Some((ch == b'[', start + 1));
    }
    let negated = matches!(pb[i], b'!' | b'^');
    if negated {
        i += 1;
    }
    let mut matched = false;
    let first_idx = i;
    while i < pb.len() {
        if pb[i] == b']' && i > first_idx {
            let hit = if negated { !matched } else { matched };
            return Some((hit, i + 1));
        }
        let lo = if pb[i] == b'\\' && i + 1 < pb.len() {
            i += 1;
            pb[i]
        } else {
            pb[i]
        };
        if i + 2 < pb.len() && pb[i + 1] == b'-' && pb[i + 2] != b']' {
            i += 2;
            let hi = if pb[i] == b'\\' && i + 1 < pb.len() {
                i += 1;
                pb[i]
            } else {
                pb[i]
            };
            if lo <= ch && ch <= hi {
                matched = true;
            }
        } else if lo == ch {
            matched = true;
        }
        i += 1;
    }
    Some((ch == b'[', start + 1))
}

fn glob_match_unicode(pattern: &str, text: &str) -> bool {
    let mut p = pattern;
    let mut t = text;
    let mut star: Option<(&str, &str)> = None;
    while let Some(tc) = t.chars().next() {
        let t_rest = &t[tc.len_utf8()..];
        if let Some(pc) = p.chars().next() {
            if pc == '*' {
                p = &p[1..];
                star = Some((p, t));
                continue;
            }
            if pc == '?' {
                p = &p[1..];
                t = t_rest;
                continue;
            }
            if pc == '\\' {
                let p_after = &p[1..];
                if let Some(esc) = p_after.chars().next()
                    && esc == tc
                {
                    p = &p_after[esc.len_utf8()..];
                    t = t_rest;
                    continue;
                }
            } else if pc == '['
                && let Some((matched, next_p)) = match_char_class_unicode(p, tc)
            {
                if matched {
                    p = next_p;
                    t = t_rest;
                    continue;
                }
            } else if pc == tc {
                p = &p[pc.len_utf8()..];
                t = t_rest;
                continue;
            }
        }
        if let Some((sp, st)) = star {
            let Some(sc) = st.chars().next() else {
                return false;
            };
            let next_st = &st[sc.len_utf8()..];
            star = Some((sp, next_st));
            p = sp;
            t = next_st;
        } else {
            return false;
        }
    }
    p.bytes().all(|b| b == b'*')
}

fn match_char_class_unicode(pattern: &str, ch: char) -> Option<(bool, &str)> {
    let mut rest = pattern.strip_prefix('[')?;
    let negated = if let Some(after) = rest.strip_prefix(['!', '^']) {
        rest = after;
        true
    } else {
        false
    };
    let mut matched = false;
    let mut first = true;
    while let Some(c) = rest.chars().next() {
        if c == ']' && !first {
            let hit = if negated { !matched } else { matched };
            return Some((hit, &rest[1..]));
        }
        first = false;
        let lo = if c == '\\' {
            rest = &rest[1..];
            let esc = rest.chars().next()?;
            rest = &rest[esc.len_utf8()..];
            esc
        } else {
            rest = &rest[c.len_utf8()..];
            c
        };
        if let Some(after_dash) = rest.strip_prefix('-')
            && !after_dash.starts_with(']')
            && let Some(hc) = after_dash.chars().next()
        {
            rest = &after_dash[hc.len_utf8()..];
            let hi = if hc == '\\' {
                let esc = rest.chars().next()?;
                rest = &rest[esc.len_utf8()..];
                esc
            } else {
                hc
            };
            if lo <= ch && ch <= hi {
                matched = true;
            }
        } else if lo == ch {
            matched = true;
        }
    }
    None
}
