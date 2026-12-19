//! 跨厂商结构化提问解析与多题回答映射（供 Codex / Claude / Agy 复用，零 I/O）。

use mesh_protocol::{QuestionItem, QuestionOption};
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
        }],
        keys: vec![key],
    })
}

/// 从结构化 `questions` JSON 数组解析单题或多题提问（兼容 Codex 同步/异步、Claude、Agy）。
pub(crate) fn parse_structured_questions(raw_questions: &[Value]) -> Option<ParsedQuestionSet> {
    let mut items = Vec::new();
    let mut keys = Vec::new();
    for (q_idx, q) in raw_questions.iter().enumerate() {
        let Some(prompt) = q
            .get("question")
            .or_else(|| q.get("title"))
            .or_else(|| q.get("prompt"))
            .or_else(|| q.get("header"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let multi_select = q
            .get("multiSelect")
            .or_else(|| q.get("multi_select"))
            .or_else(|| q.get("is_multi_select"))
            .or_else(|| q.get("allowMultiple"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| detect_multi_select_hint(&prompt));
        let key = q
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| prompt.clone());
        let id = format!("q-{q_idx}");
        let options = q
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| parse_options(arr))
            .unwrap_or_default();
        keys.push(key);
        items.push(QuestionItem {
            id,
            prompt,
            options,
            multi_select,
        });
    }
    build_question_set(items, keys)
}

/// 解析 ACP（如 `agy acp`）将 `ask_question` 渲染成的编号列表文本（`- [1] ...` / `1. ...`）。
pub(crate) fn parse_numbered_question_text(text: &str) -> Option<ParsedQuestionSet> {
    let mut items = Vec::new();
    let mut keys = Vec::new();
    let mut current_prompt: Option<String> = None;
    let mut current_options: Vec<QuestionOption> = Vec::new();

    let flush = |items: &mut Vec<QuestionItem>,
                 keys: &mut Vec<String>,
                 prompt_slot: &mut Option<String>,
                 opts_slot: &mut Vec<QuestionOption>| {
        if let Some(prompt) = prompt_slot.take()
            && !opts_slot.is_empty()
        {
            let idx = items.len();
            let multi_select = detect_multi_select_hint(&prompt);
            let opts = std::mem::take(opts_slot);
            keys.push(prompt.clone());
            items.push(QuestionItem {
                id: format!("q-{idx}"),
                prompt,
                options: opts,
                multi_select,
            });
        } else {
            opts_slot.clear();
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !current_options.is_empty() {
                flush(
                    &mut items,
                    &mut keys,
                    &mut current_prompt,
                    &mut current_options,
                );
            }
            continue;
        }
        if let Some(opt_label) = parse_numbered_option_line(line) {
            if current_prompt.is_some() {
                let opt_idx = current_options.len();
                current_options.push(QuestionOption {
                    id: format!("opt-{opt_idx}"),
                    label: opt_label.to_owned(),
                });
            }
            continue;
        }
        if !current_options.is_empty() {
            flush(
                &mut items,
                &mut keys,
                &mut current_prompt,
                &mut current_options,
            );
        }
        // 忽略尾部纯引导语（如「Reply with ...」），保留真正的问题正文。
        if line.starts_with("Reply with") || line.starts_with("请回复") {
            continue;
        }
        current_prompt = Some(match current_prompt.take() {
            Some(prev) if !prev.is_empty() => format!("{prev} {line}"),
            _ => line.to_owned(),
        });
    }
    flush(
        &mut items,
        &mut keys,
        &mut current_prompt,
        &mut current_options,
    );
    build_question_set(items, keys)
}

/// 将前端提交的回答文本按题号映射回每个问题的 key（支持单题直填与多题 `1. ...` 分行回答）。
pub(crate) fn decode_answers_by_key(keys: &[String], raw_answer: &str) -> Vec<(String, String)> {
    let trimmed = raw_answer.trim();
    if keys.is_empty() {
        return vec![("answer".to_owned(), trimmed.to_owned())];
    }
    if keys.len() == 1 {
        return vec![(keys[0].clone(), trimmed.to_owned())];
    }
    let mut numbered: Vec<(usize, String)> = Vec::new();
    for line in trimmed.lines() {
        let s = line.trim();
        if let Some((idx, rest)) = parse_answer_line(s) {
            numbered.push((idx, rest.to_owned()));
        } else if let Some(last) = numbered.last_mut()
            && !s.is_empty()
        {
            last.1.push('\n');
            last.1.push_str(s);
        }
    }
    let mut out = Vec::with_capacity(keys.len());
    for (i, key) in keys.iter().enumerate() {
        let ans = if numbered.is_empty() {
            trimmed.to_owned()
        } else {
            numbered
                .iter()
                .find(|(num, _)| *num == i + 1)
                .map(|(_, text)| text.clone())
                .unwrap_or_default()
        };
        out.push((key.clone(), ans));
    }
    out
}

fn parse_options(arr: &[Value]) -> Vec<QuestionOption> {
    arr.iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let label = item
                .get("label")
                .or_else(|| item.get("value"))
                .and_then(Value::as_str)
                .or_else(|| item.as_str())?
                .trim();
            if label.is_empty() {
                return None;
            }
            let desc = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != label);
            let full_label = match desc {
                Some(d) => format!("{label} — {d}"),
                None => label.to_owned(),
            };
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("opt-{idx}"));
            Some(QuestionOption {
                id,
                label: full_label,
            })
        })
        .collect()
}

fn build_question_set(items: Vec<QuestionItem>, keys: Vec<String>) -> Option<ParsedQuestionSet> {
    if items.is_empty() {
        return None;
    }
    Some(ParsedQuestionSet { items, keys })
}

fn detect_multi_select_hint(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("select all")
        || lower.contains("multiple")
        || prompt.contains("多选")
        || prompt.contains("哪些")
}

fn parse_numbered_option_line(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim_start();
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some((num, tail)) = after_open.split_once(']')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit())
    {
        let label = tail.trim();
        return (!label.is_empty()).then_some(label);
    }
    let (num, tail) = rest.split_once(['.', ')'])?;
    let label = tail.trim();
    (!num.is_empty()
        && num.bytes().all(|c| c.is_ascii_digit())
        && tail.starts_with(char::is_whitespace)
        && !label.is_empty())
    .then_some(label)
}

fn parse_answer_line(line: &str) -> Option<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut digits_end = 0;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    if digits_end == 0 || digits_end >= bytes.len() {
        return None;
    }
    let sep = bytes[digits_end];
    if sep != b'.' && sep != b')' && sep != b':' {
        return None;
    }
    let idx: usize = line[..digits_end].parse().ok()?;
    let rest = line[digits_end + 1..].trim();
    Some((idx, rest))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_codex_async_and_claude_multi_questions() {
        let codex = json!([
            { "title": "你想让我接下来做什么？", "options": ["方案A", "方案B"] }
        ]);
        let parsed = parse_structured_questions(codex.as_array().expect("arr")).expect("parsed");
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].prompt, "你想让我接下来做什么？");
        assert_eq!(parsed.items[0].options.len(), 2);

        let claude = json!([
            {
                "question": "选择部署方式",
                "multiSelect": false,
                "options": [{ "label": "Docker", "description": "容器部署" }, { "label": "Binary" }]
            },
            {
                "question": "需要哪些模块？",
                "multiSelect": true,
                "options": [{ "label": "Relay" }, { "label": "Docs" }]
            }
        ]);
        let multi = parse_structured_questions(claude.as_array().expect("arr")).expect("multi");
        assert_eq!(multi.items.len(), 2);
        assert!(!multi.items[0].multi_select);
        assert!(multi.items[1].multi_select);
        assert_eq!(multi.items[0].options[0].label, "Docker — 容器部署");

        let mapped = decode_answers_by_key(&multi.keys, "1. Docker\n2. Relay、Docs");
        assert_eq!(
            mapped,
            vec![
                ("选择部署方式".to_owned(), "Docker".to_owned()),
                ("需要哪些模块？".to_owned(), "Relay、Docs".to_owned()),
            ]
        );
    }

    #[test]
    fn agy_accepts_numbered_labels_but_not_versions_or_blank_options() {
        let parsed = parse_numbered_question_text("如何安装？\n1. 源码\n2) 二进制\n* 10.\t容器")
            .expect("编号选项");
        let labels: Vec<_> = parsed.items[0]
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect();
        assert_eq!(labels, ["源码", "二进制", "容器"]);
        for invalid in [
            "1.2",
            "2.3.0 更新",
            "1)选项",
            "1.  ",
            "1)\t",
            ". 空",
            "A. 字母",
        ] {
            assert_eq!(parse_numbered_option_line(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn parses_agy_numbered_question_blocks() {
        let text = "\n设置页怎么处理？\n- [1] 做成真实功能\n- [2] 删掉按钮\n\n本轮要做哪些？\n- [1] wss-relay\n- [2] README\n";
        let parsed = parse_numbered_question_text(text).expect("parsed");
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0].prompt, "设置页怎么处理？");
        assert_eq!(parsed.items[0].options.len(), 2);
        assert!(!parsed.items[0].multi_select);
        assert!(parsed.items[1].multi_select);
        assert_eq!(parsed.items[1].options[1].label, "README");

        let fallback = parse_question_or_prompt(&json!({ "prompt": "输入分支名" }), Some("answer"))
            .expect("fallback prompt");
        assert_eq!(fallback.items.len(), 1);
        assert_eq!(fallback.items[0].prompt, "输入分支名");
        assert_eq!(fallback.keys, vec!["answer"]);
    }
}
