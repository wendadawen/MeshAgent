//! 全文搜索分词、Unicode 归一化（全角拉丁、德语 ß/ss、NFD 日文浊音、Emoji）、FTS5 查询构造与摘要裁剪。

/// 检索表达式最大字符数与 FTS5 子句数（超出部分由 Rust 精确后置过滤，不静默丢弃必含词）。
const MAX_QUERY_CHARS: usize = 256;
const MAX_QUERY_CLAUSES: usize = 32;

pub(super) fn format_session_meta(title: &str, cwd: &str) -> String {
    match (title.trim(), cwd.trim()) {
        ("", "") => String::new(),
        (t, "") => t.to_owned(),
        ("", c) => c.to_owned(),
        (t, c) => format!("{t} {c}"),
    }
}

fn is_cjk(ch: char) -> bool {
    let c = ch as u32;
    if matches!(c, 0x3099 | 0x309A) {
        return false;
    }
    (0x3040..=0x30FF).contains(&c)
        || (0x31F0..=0x31FF).contains(&c)
        || (0x3400..=0x4DBF).contains(&c)
        || (0x4E00..=0x9FFF).contains(&c)
        || (0xAC00..=0xD7AF).contains(&c)
        || (0xF900..=0xFAFF).contains(&c)
        || (0xFF65..=0xFF9F).contains(&c)
        || (0x20000..=0x2A6DF).contains(&c)
        || (0x2A700..=0x2EE5F).contains(&c)
        || (0x2F800..=0x2FA1F).contains(&c)
        || (0x30000..=0x323AF).contains(&c)
}

fn is_emoji(ch: char) -> bool {
    let c = ch as u32;
    (0x2600..=0x27BF).contains(&c) || (0x1F000..=0x1FAFF).contains(&c)
}

fn is_combining_diacritic(ch: char) -> bool {
    let c = ch as u32;
    (0x0300..=0x036F).contains(&c)
        || (0x1AB0..=0x1AFF).contains(&c)
        || (0x1DC0..=0x1DFF).contains(&c)
        || (0x20D0..=0x20FF).contains(&c)
        || (0x3099..=0x309A).contains(&c)
        || (0xFE20..=0xFE2F).contains(&c)
}

/// 将全角拉丁/数字折叠为半角 ASCII（V50-300）。
fn fold_fullwidth(ch: char) -> char {
    let c = ch as u32;
    if (0xFF10..=0xFF19).contains(&c)
        || (0xFF21..=0xFF3A).contains(&c)
        || (0xFF41..=0xFF5A).contains(&c)
    {
        char::from_u32(c - 0xFEE0).unwrap_or(ch)
    } else {
        ch
    }
}

/// 将日文 NFD 假名 + 组合浊音/半浊音（`U+3099/309A`）归一化为 NFC 单字（BUG-075）。
fn compose_kana_mark(prev: char, mark: char) -> Option<char> {
    let (c, voiced, semi) = (prev as u32, mark == '\u{3099}', mark == '\u{309A}');
    let step = u32::from(voiced) + 2 * u32::from(semi);
    let out = match c {
        0x304B..=0x3061 | 0x30AB..=0x30C1 if voiced && c % 2 == 1 => c + 1,
        0x3064..=0x3068 | 0x30C4..=0x30C8 if voiced && c % 2 == 0 => c + 1,
        0x309D | 0x30FD if voiced => c + 1,
        0x306F..=0x307B if step > 0 && (c - 0x306F) % 3 == 0 => c + step,
        0x30CF..=0x30DB if step > 0 && (c - 0x30CF) % 3 == 0 => c + step,
        0x3046 if voiced => 0x3094,
        0x30A6 if voiced => 0x30F4,
        0x30EF..=0x30F2 if voiced => c + 8,
        _ => return None,
    };
    char::from_u32(out)
}

/// 将德语 `ß`/`ẞ` 折叠为 `ss`，并归一化全角拉丁数字（供分词与后置精确校验共用）。
pub(super) fn normalize_for_match(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let ch = fold_fullwidth(ch);
        if matches!(ch, 'ß' | 'ẞ') {
            out.push_str("ss");
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// 将连续中日韩字符（含 Ext-B..I 与假名 `・`）拆成空格分隔单字，合并 NFD 组合浊音与音标，
/// 同时支持全角拉丁、德语 `ß`→`ss` 与纯 Emoji 检索。
pub(super) fn tokenize_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut prev_space = true;
    let mut last_cjk: Option<char> = None;
    for raw_ch in text.chars() {
        let ch = fold_fullwidth(raw_ch);
        if is_cjk(ch) {
            if !prev_space {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            (prev_space, last_cjk) = (true, Some(ch));
        } else if is_emoji(ch) {
            if !prev_space {
                out.push(' ');
            }
            out.push_str(&format!("emj{:x} ", ch as u32));
            (prev_space, last_cjk) = (true, None);
        } else if matches!(ch, 'ß' | 'ẞ') {
            out.push_str("ss");
            (prev_space, last_cjk) = (false, None);
        } else if ch.is_alphanumeric() {
            out.push(ch);
            (prev_space, last_cjk) = (false, None);
        } else if is_combining_diacritic(ch) {
            if let Some(prev) = last_cjk {
                if let Some(composed) = compose_kana_mark(prev, ch) {
                    let sp = out.ends_with(' ');
                    if sp {
                        out.pop();
                    }
                    out.pop();
                    out.push(composed);
                    if sp {
                        out.push(' ');
                    }
                    last_cjk = Some(composed);
                }
            } else if !prev_space {
                out.push(ch);
            }
        } else {
            if !prev_space {
                out.push(' ');
            }
            (prev_space, last_cjk) = (true, None);
        }
    }
    out.trim().to_owned()
}

/// 构造安全的 FTS5 MATCH 表达式并返回超出 32 子句上限的必含词列表（供 Rust 后置精确过滤，避免静默丢词）。
pub(super) fn build_fts_query_parts(raw: &str) -> Option<(String, Vec<String>)> {
    let bounded = crate::util::truncate_chars(raw, MAX_QUERY_CHARS);
    let mut clauses = Vec::new();
    let mut extra_terms = Vec::new();
    for part in bounded.split_whitespace() {
        let mut cjk_run = Vec::new();
        let mut word_run = String::new();
        let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>, extra: &mut Vec<String>| {
            if !run.is_empty() {
                if out.len() < MAX_QUERY_CLAUSES {
                    let spaced = run
                        .iter()
                        .map(char::to_string)
                        .collect::<Vec<_>>()
                        .join(" ");
                    out.push(format!("\"{spaced}\""));
                } else {
                    extra.push(normalize_for_match(&run.iter().collect::<String>()));
                }
            }
            run.clear();
        };
        let flush_word = |run: &mut String, out: &mut Vec<String>, extra: &mut Vec<String>| {
            if !run.is_empty() {
                if out.len() < MAX_QUERY_CLAUSES {
                    out.push(format!("\"{run}\"*"));
                } else {
                    extra.push(normalize_for_match(run));
                }
            }
            run.clear();
        };
        for raw_ch in part.chars() {
            let ch = fold_fullwidth(raw_ch);
            if is_cjk(ch) {
                flush_word(&mut word_run, &mut clauses, &mut extra_terms);
                cjk_run.push(ch);
            } else if is_emoji(ch) {
                flush_cjk(&mut cjk_run, &mut clauses, &mut extra_terms);
                flush_word(&mut word_run, &mut clauses, &mut extra_terms);
                let token = format!("emj{:x}", ch as u32);
                if clauses.len() < MAX_QUERY_CLAUSES {
                    clauses.push(format!("\"{token}\"*"));
                } else {
                    extra_terms.push(ch.to_string());
                }
            } else if matches!(ch, 'ß' | 'ẞ') {
                flush_cjk(&mut cjk_run, &mut clauses, &mut extra_terms);
                word_run.push_str("ss");
            } else if ch.is_alphanumeric() {
                flush_cjk(&mut cjk_run, &mut clauses, &mut extra_terms);
                word_run.push(ch);
            } else if is_combining_diacritic(ch) {
                if let Some(prev) = cjk_run.last().copied() {
                    if let Some(composed) = compose_kana_mark(prev, ch)
                        && let Some(slot) = cjk_run.last_mut()
                    {
                        *slot = composed;
                    }
                } else if !word_run.is_empty() {
                    word_run.push(ch);
                }
            } else {
                flush_cjk(&mut cjk_run, &mut clauses, &mut extra_terms);
                flush_word(&mut word_run, &mut clauses, &mut extra_terms);
            }
        }
        flush_cjk(&mut cjk_run, &mut clauses, &mut extra_terms);
        flush_word(&mut word_run, &mut clauses, &mut extra_terms);
    }
    if clauses.is_empty() {
        None
    } else {
        Some((clauses.join(" AND "), extra_terms))
    }
}

#[cfg(test)]
pub(super) fn build_fts_query(raw: &str) -> Option<String> {
    build_fts_query_parts(raw).map(|(q, _)| q)
}

fn first_snippet_term(query: &str) -> String {
    let mut term = String::new();
    let mut is_cjk_term = false;
    for raw_ch in query.chars() {
        let ch = fold_fullwidth(raw_ch);
        if is_cjk(ch) {
            if !term.is_empty() && !is_cjk_term {
                break;
            }
            is_cjk_term = true;
            term.push(ch);
        } else if ch.is_alphanumeric() || is_emoji(ch) {
            if !term.is_empty() && is_cjk_term {
                break;
            }
            term.push(ch);
        } else if is_combining_diacritic(ch) && !term.is_empty() {
            if is_cjk_term {
                if let Some(c) = term.pop().and_then(|p| compose_kana_mark(p, ch)) {
                    term.push(c);
                }
            } else {
                term.push(ch);
            }
        } else if !term.is_empty() {
            break;
        }
    }
    term
}

/// 在原文中围绕首个命中词裁剪单行摘要（将小写展开下标映射回原文字符索引）。
pub(super) fn extract_snippet(raw: &str, query: &str) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= 120 {
        return compact;
    }
    let (mut lower_chars, mut lower_to_orig) = (
        Vec::with_capacity(chars.len()),
        Vec::with_capacity(chars.len()),
    );
    for (orig_idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            lower_to_orig.push(orig_idx);
        }
    }
    let needle: Vec<char> = first_snippet_term(query)
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    let match_pos = (!needle.is_empty() && needle.len() <= lower_chars.len())
        .then(|| {
            lower_chars
                .windows(needle.len())
                .position(|w| w == needle.as_slice())
                .and_then(|pos| lower_to_orig.get(pos).copied())
        })
        .flatten()
        .unwrap_or(0);
    let start = match_pos.saturating_sub(32).min(chars.len());
    let end = start.saturating_add(120).min(chars.len());
    let mut out = String::with_capacity(124);
    if start > 0 {
        out.push('…');
    }
    out.extend(chars.get(start..end).unwrap_or(&[]));
    if end < chars.len() {
        out.push('…');
    }
    out
}
