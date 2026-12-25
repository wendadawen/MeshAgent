//! ACP `elicitation` 表单回答匹配辅助：自然数字题号排序、布尔/数值解析与最长选项前缀贪心切分。

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::Value;

use crate::acp::elicitation::ChoiceSpec;

pub(super) fn match_choice<'a>(choices: &'a [ChoiceSpec], raw: &str) -> Option<&'a str> {
    choices
        .iter()
        .find(|c| c.const_val == raw)
        .or_else(|| choices.iter().find(|c| c.const_val.trim() == raw))
        .or_else(|| choices.iter().find(|c| c.label == raw))
        .or_else(|| choices.iter().find(|c| c.label.eq_ignore_ascii_case(raw)))
        .map(|c| c.const_val.as_str())
}

pub(super) fn parse_boolean_answer(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "是" | "yes" | "y" | "1" => Some(true),
        "false" | "否" | "no" | "n" | "0" => Some(false),
        _ => None,
    }
}

pub(super) fn parse_number_answer(raw: &str, integer: bool) -> Option<serde_json::Number> {
    let trimmed = raw.trim();
    if let Ok(v) = trimmed.parse::<i64>() {
        return Some(serde_json::Number::from(v));
    }
    if let Ok(v) = trimmed.parse::<u64>() {
        return Some(serde_json::Number::from(v));
    }
    if integer {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .and_then(serde_json::Number::from_f64)
}

/// 在 `'、'` / `'\n'` / 字符串末尾边界上按最长前缀贪心消费已知选项，兼容含 `'、'` 的选项标签。
pub(super) fn consume_longest_choice_prefix<'a, 'b>(
    choices: &'a [ChoiceSpec],
    rest: &'b str,
) -> Option<(&'a str, &'b str)> {
    let mut best: Option<(usize, u8, &'a str, &'b str)> = None;
    for choice in choices {
        let candidates = [
            (choice.const_val.as_str(), 3u8, false),
            (choice.const_val.trim(), 3u8, false),
            (choice.label.as_str(), 2u8, false),
            (choice.label.as_str(), 1u8, true),
        ];
        for (tok, rank, ignore_case) in candidates {
            if tok.is_empty() {
                continue;
            }
            let matched = rest.get(..tok.len()).is_some_and(|head| {
                if ignore_case {
                    head.eq_ignore_ascii_case(tok)
                } else {
                    head == tok
                }
            });
            if !matched {
                continue;
            }
            let after = rest[tok.len()..].trim_start_matches([' ', '\t', '\r']);
            if !after.is_empty() && !after.starts_with('、') && !after.starts_with('\n') {
                continue;
            }
            let key = (tok.len(), rank);
            if best.is_none_or(|(b_len, b_rank, ..)| key > (b_len, b_rank)) {
                best = Some((tok.len(), rank, choice.const_val.as_str(), after));
            }
        }
    }
    best.map(|(_, _, val, after)| (val, after))
}

pub(super) fn parse_multi_choice_answer(choices: &[ChoiceSpec], raw: &str) -> (Vec<Value>, String) {
    let mut selected: Vec<Value> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut extra = String::new();
    let mut pending_sep: Option<char> = None;
    let mut rest = raw;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '、');
        if rest.is_empty() {
            break;
        }
        if let Some((const_val, after)) = consume_longest_choice_prefix(choices, rest) {
            if seen.insert(const_val) {
                selected.push(Value::String(const_val.to_owned()));
            }
            pending_sep = None;
            rest = after;
            continue;
        }
        let end = rest.find(['、', '\n']).unwrap_or(rest.len());
        let seg = rest[..end].trim();
        if !seg.is_empty() {
            if !extra.is_empty() {
                extra.push(pending_sep.unwrap_or('\n'));
            }
            extra.push_str(seg);
        }
        pending_sep = rest[end..].chars().next();
        rest = &rest[end..];
    }
    (selected, extra)
}

pub(super) fn split_single_with_other<'a>(
    choices: &'a [ChoiceSpec],
    raw: &str,
    has_other: bool,
) -> Option<(&'a str, String)> {
    if !has_other {
        return None;
    }
    let (const_val, after) = consume_longest_choice_prefix(choices, raw.trim())?;
    let extra = after
        .trim_start_matches(|c: char| c.is_whitespace() || c == '、')
        .trim();
    (!extra.is_empty()).then(|| (const_val, extra.to_owned()))
}

/// 自然数字序比较（确保 `q1, q2, ..., q10` 而非 `q1, q10, q2`）。
pub(super) fn natural_key_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.as_bytes();
    let mut ib = b.as_bytes();
    while !ia.is_empty() && !ib.is_empty() {
        let da = ia[0].is_ascii_digit();
        let db = ib[0].is_ascii_digit();
        if da && db {
            let ea = ia
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(ia.len());
            let eb = ib
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(ib.len());
            let na = &ia[..ea];
            let nb = &ib[..eb];
            let sa = strip_leading_zeros(na);
            let sb = strip_leading_zeros(nb);
            let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
            if ord != Ordering::Equal {
                return ord;
            }
            let len_ord = na.len().cmp(&nb.len());
            if len_ord != Ordering::Equal {
                return len_ord;
            }
            ia = &ia[ea..];
            ib = &ib[eb..];
        } else {
            let ord = ia[0].cmp(&ib[0]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia = &ia[1..];
            ib = &ib[1..];
        }
    }
    ia.len().cmp(&ib.len())
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let idx = bytes.iter().position(|&b| b != b'0').unwrap_or(bytes.len());
    &bytes[idx..]
}
