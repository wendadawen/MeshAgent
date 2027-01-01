//! 跨厂商结构化提问解析与多题回答映射（供 Codex / Claude / Agy 复用，零 I/O）。

use crate::traits::ProviderError;
use mesh_protocol::{QuestionAnswer, QuestionItem, QuestionOption};
use serde_json::Value;

/// 统一解析后的提问集合（完整子问题清单与回答键）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedQuestionSet {
    pub items: Vec<QuestionItem>,
    pub keys: Vec<String>,
}

/// 先尝试解析 `questions` 结构化数组，无结构化题组时回退读取单题纯文本 `prompt`。
///
/// `fallback_key` 为 `Some(k)` 时纯文本题以 `k` 为回答键，否则以题干本身为回答键。
pub(crate) fn parse_question_or_prompt(
    obj: &Value,
    fallback_key: Option<&str>,
) -> Option<ParsedQuestionSet> {
    if let Some(arr) = obj.get("questions").and_then(Value::as_array)
        && let Some(parsed) = parse_structured_questions(arr)
    {
        return Some(parsed);
    }
    let prompt = obj
        .get("prompt")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if prompt.is_empty() {
        return None;
    }
    let key = fallback_key.map_or_else(|| prompt.clone(), str::to_owned);
    Some(ParsedQuestionSet {
        items: vec![QuestionItem {
            id: "q-0".into(),
            prompt,
            options: Vec::new(),
            multi_select: false,
            required: false,
            allow_text: true,
        }],
        keys: vec![key],
    })
}

/// 从结构化 `questions` JSON 数组解析单题或多题提问（兼容 Codex 同步/异步、Claude、Agy）。
pub(crate) fn parse_structured_questions(raw_questions: &[Value]) -> Option<ParsedQuestionSet> {
    let mut items = Vec::new();
    let mut keys = Vec::new();
    for q in raw_questions {
        let Some(prompt) = ["question", "title", "prompt", "header"]
            .into_iter()
            .find_map(|key| {
                q.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_owned)
        else {
            continue;
        };
        let multi_select = [
            "multiSelect",
            "multi_select",
            "is_multi_select",
            "allowMultiple",
        ]
        .into_iter()
        .find_map(|key| q.get(key).and_then(Value::as_bool))
        .unwrap_or_else(|| detect_multi_select_hint(&prompt));
        let key = q
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| prompt.clone());
        let id = format!("q-{}", items.len());
        let options = q
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| parse_options(arr))
            .unwrap_or_default();
        keys.push(key);
        items.push(QuestionItem {
            id,
            prompt,
            required: q.get("required").and_then(Value::as_bool).unwrap_or(false),
            allow_text: options.is_empty()
                || q.get("isOther")
                    .or_else(|| q.get("allowText"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            options,
            multi_select,
        });
    }
    build_question_set(items, keys)
}

/// 解析 ACP（如 `agy acp`）将 `ask_question` 渲染成的编号列表文本（`- [1] ...` / `1. ...`）。
pub(crate) fn parse_numbered_question_text(text: &str) -> Option<ParsedQuestionSet> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut items = Vec::new();
    let mut keys = Vec::new();
    let mut current_prompt: Option<String> = None;
    let mut current_options: Vec<QuestionOption> = Vec::new();
    let mut used_bracket_options = false;

    let flush = |items: &mut Vec<QuestionItem>,
                 keys: &mut Vec<String>,
                 prompt_slot: &mut Option<String>,
                 opts_slot: &mut Vec<QuestionOption>,
                 bracket_flag: &mut bool| {
        let is_bracket = std::mem::take(bracket_flag);
        if let Some(prompt) = prompt_slot.take()
            && !opts_slot.is_empty()
            && (is_bracket || looks_like_question_prompt(&prompt))
        {
            let idx = items.len();
            let multi_select = detect_multi_select_hint(&prompt);
            let opts = std::mem::take(opts_slot);
            keys.push(prompt.clone());
            items.push(QuestionItem {
                id: format!("q-{idx}"),
                prompt,
                options: opts,
                required: false,
                allow_text: true,
                multi_select,
            });
        } else {
            opts_slot.clear();
        }
    };

    let mut saw_blank_line = false;
    for (idx, &line) in lines.iter().enumerate() {
        if line.is_empty() {
            if !current_options.is_empty() {
                flush(
                    &mut items,
                    &mut keys,
                    &mut current_prompt,
                    &mut current_options,
                    &mut used_bracket_options,
                );
                saw_blank_line = false;
            } else if current_prompt.is_some() {
                // 暂留当前题干以支持「题干 + 空行 + 选项」，但若后续仍是普通文本则开启新题防无选项串题。
                saw_blank_line = true;
            }
            continue;
        }
        if let Some(opt_label) = parse_bracket_option_line(line) {
            saw_blank_line = false;
            if current_prompt.is_some() {
                let opt_idx = current_options.len();
                used_bracket_options = true;
                current_options.push(QuestionOption {
                    description: None,
                    id: format!("opt-{opt_idx}"),
                    label: opt_label.to_owned(),
                });
            }
            continue;
        }
        let next_non_empty = lines[idx + 1..].iter().copied().find(|l| !l.is_empty());
        let followed_by_bracket_opt =
            next_non_empty.is_some_and(|next| parse_bracket_option_line(next).is_some());
        if let Some(opt_label) = parse_plain_numbered_option_line(line) {
            if followed_by_bracket_opt || (current_prompt.is_none() && !used_bracket_options) {
                if !current_options.is_empty() {
                    flush(
                        &mut items,
                        &mut keys,
                        &mut current_prompt,
                        &mut current_options,
                        &mut used_bracket_options,
                    );
                }
                saw_blank_line = false;
                current_prompt = Some(opt_label.to_owned());
                continue;
            }
            saw_blank_line = false;
            if current_prompt.is_some() && !used_bracket_options {
                let opt_idx = current_options.len();
                current_options.push(QuestionOption {
                    description: None,
                    id: format!("opt-{opt_idx}"),
                    label: opt_label.to_owned(),
                });
            }
            continue;
        }
        if is_empty_numbered_option_line(line) {
            continue;
        }
        if !current_options.is_empty() {
            flush(
                &mut items,
                &mut keys,
                &mut current_prompt,
                &mut current_options,
                &mut used_bracket_options,
            );
            saw_blank_line = false;
        }
        // 仅忽略纯引导语（如「Reply with ...」/「请回复编号」），保留带问号或后续紧跟选项的问题正文。
        let is_reply_hint = (line.starts_with("Reply with") || line.starts_with("请回复"))
            && !line.ends_with(['?', '？'])
            && !followed_by_bracket_opt;
        if is_reply_hint {
            continue;
        }
        current_prompt = Some(if saw_blank_line {
            saw_blank_line = false;
            line.to_owned()
        } else {
            match current_prompt.take() {
                Some(prev) if !prev.is_empty() => format!("{prev} {line}"),
                _ => line.to_owned(),
            }
        });
    }
    flush(
        &mut items,
        &mut keys,
        &mut current_prompt,
        &mut current_options,
        &mut used_bracket_options,
    );
    build_question_set(items, keys)
}

pub(crate) type CheckedAnswer<'a> = (usize, &'a QuestionAnswer, Vec<String>);

/// 先核验题目、选项和自由文本，再按题目顺序交给各家原生协议编码。
pub(crate) fn checked_answers<'a>(
    items: &[QuestionItem],
    answers: &'a [QuestionAnswer],
) -> Result<Vec<CheckedAnswer<'a>>, ProviderError> {
    use std::collections::HashMap;
    let mut pending: HashMap<_, _> = answers.iter().map(|a| (a.item_id.as_str(), a)).collect();
    if pending.len() != answers.len() {
        return Err(ProviderError::InvalidInput("同一题不能重复提交".into()));
    }
    let mut result = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let invalid =
            |detail: &str| ProviderError::InvalidInput(format!("第 {} 题{detail}", index + 1));
        let Some(answer) = pending
            .remove(item.id.as_str())
            .filter(|a| !a.option_ids.is_empty() || !a.text.trim().is_empty())
        else {
            if item.required {
                return Err(invalid("为必填项"));
            }
            continue;
        };
        if !item.multi_select && answer.option_ids.len() > 1 {
            return Err(invalid("只能选择一项"));
        }
        let mut options: HashMap<_, _> = item.options.iter().map(|o| (&o.id, &o.label)).collect();
        let mut values = Vec::new();
        for id in &answer.option_ids {
            values.push(
                options
                    .remove(id)
                    .ok_or_else(|| invalid("包含无效或重复选项"))?
                    .clone(),
            );
        }
        let text = answer.text.trim();
        if !text.is_empty() {
            if !item.allow_text {
                return Err(invalid("请从选项中选择"));
            }
            values.push(text.to_owned());
        }
        result.push((index, answer, values));
    }
    if !pending.is_empty() {
        return Err(ProviderError::InvalidInput("回答的题目不存在".into()));
    }
    if result.is_empty() {
        return Err(ProviderError::InvalidInput("回答不能为空".into()));
    }
    Ok(result)
}

/// 为历史记录与异步提问生成可读正文。同步提问始终使用原始结构化回答。
pub fn question_summary(
    items: &[QuestionItem],
    answers: &[QuestionAnswer],
) -> Result<String, ProviderError> {
    Ok(checked_answers(items, answers)?
        .into_iter()
        .map(|(i, _, values)| {
            let value = values.join("、");
            if items.len() == 1 {
                value
            } else {
                format!("{}. {value}", i + 1)
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

impl ParsedQuestionSet {
    pub(crate) fn answers(
        &self,
        answers: &[QuestionAnswer],
    ) -> Result<Vec<(String, Vec<String>)>, ProviderError> {
        checked_answers(&self.items, answers)?
            .into_iter()
            .map(|(i, _, values)| {
                self.keys
                    .get(i)
                    .cloned()
                    .map(|key| (key, values))
                    .ok_or_else(|| ProviderError::InvalidInput("缺少题目标识".into()))
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) fn answer(id: &str, ids: &[&str], text: &str) -> QuestionAnswer {
    QuestionAnswer {
        item_id: id.into(),
        option_ids: ids.iter().map(|s| s.to_string()).collect(),
        text: text.into(),
    }
}

fn parse_options(arr: &[Value]) -> Vec<QuestionOption> {
    let mut out = Vec::new();
    for item in arr {
        let Some(label) = ["label", "value"]
            .into_iter()
            .find_map(|key| {
                item.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| item.as_str().map(str::trim).filter(|s| !s.is_empty()))
        else {
            continue;
        };
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != label);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("opt-{}", out.len()));
        out.push(QuestionOption {
            description: desc.map(str::to_owned),
            id,
            label: label.to_owned(),
        });
    }
    out
}

fn build_question_set(items: Vec<QuestionItem>, keys: Vec<String>) -> Option<ParsedQuestionSet> {
    if items.is_empty() {
        return None;
    }
    Some(ParsedQuestionSet { items, keys })
}

fn detect_multi_select_hint(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    if [
        "单选",
        "不可多选",
        "不支持多选",
        "不要多选",
        "别多选",
        "勿多选",
        "非多选",
        "不得多选",
        "禁止多选",
        "只能选一个",
        "仅选一项",
        "任选其一",
        "选一个",
        "选一项",
    ]
    .iter()
    .any(|cue| prompt.contains(cue))
        || [
            "select one",
            "choose one",
            "pick one",
            "single choice",
            "single select",
            "only one",
        ]
        .iter()
        .any(|cue| lower.contains(cue))
    {
        return false;
    }
    [
        "select all",
        "choose all",
        "check all",
        "all that apply",
        "select multiple",
        "choose multiple",
        "pick multiple",
        "multiple choices",
        "multiple options",
        "multi-select",
        "one or more",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
        || prompt.contains("多选")
        || prompt.contains("哪些")
}

fn is_empty_numbered_option_line(line: &str) -> bool {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim_start();
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some((num, tail)) = after_open.split_once(']')
    {
        return !num.is_empty()
            && num.bytes().all(|c| c.is_ascii_digit())
            && tail.trim().is_empty();
    }
    if let Some((num, tail)) = rest.split_once(['.', ')']) {
        return !num.is_empty()
            && num.bytes().all(|c| c.is_ascii_digit())
            && tail.trim().is_empty();
    }
    false
}

fn looks_like_question_prompt(prompt: &str) -> bool {
    let trimmed = prompt.trim();
    if trimmed.ends_with(['?', '？']) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    ["请选择", "请确认", "哪一个", "哪一项", "哪些"]
        .iter()
        .any(|cue| trimmed.contains(cue))
        || ["select ", "choose ", "pick ", "which "]
            .iter()
            .any(|cue| lower.contains(cue))
}

fn parse_bracket_option_line(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim_start();
    let after_open = rest.strip_prefix('[')?;
    let (num, tail) = after_open.split_once(']')?;
    if !num.is_empty() && num.bytes().all(|c| c.is_ascii_digit()) {
        let label = tail.trim();
        return (!label.is_empty()).then_some(label);
    }
    None
}

fn parse_plain_numbered_option_line(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim_start();
    let (num, tail) = rest.split_once(['.', ')'])?;
    let label = tail.trim();
    (!num.is_empty()
        && num.bytes().all(|c| c.is_ascii_digit())
        && tail.starts_with(char::is_whitespace)
        && !label.is_empty())
    .then_some(label)
}

#[cfg(test)]
fn parse_numbered_option_line(line: &str) -> Option<&str> {
    parse_bracket_option_line(line).or_else(|| parse_plain_numbered_option_line(line))
}

#[cfg(test)]
#[path = "question_tests.rs"]
mod tests;
