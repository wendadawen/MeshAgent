//! ACP 同步原生提问解析与回包映射（覆盖 `session/elicitation` 表单与 `interaction_*` 权限转提问）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::{QuestionItem, QuestionOption};
use serde_json::{Map, Value, json};

use crate::acp::elicitation_match::{
    match_choice, natural_key_cmp, parse_boolean_answer, parse_multi_choice_answer,
    parse_number_answer, split_single_with_other,
};
use crate::acp::permission::{
    allows_builtin_auto_match, cancelled_outcome, has_diff_content, has_shell_input,
};
use crate::json_util::str_field;
use crate::question::{decode_answers_by_key, has_numbered_answer_line};

/// ACP 上游提问回包信封格式（上游 ACP 草案 `session/elicitation` 与正式规范 `elicitation/create` 并存）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElicitationEnvelope {
    /// `session/elicitation` 与 `_session/elicitation`：`{ "action": { "action": "...", ... } }`。
    LegacyNested,
    /// `elicitation/create`：`{ "action": "...", ... }`。
    Flat,
}

#[derive(Debug, Clone)]
pub(super) struct ChoiceSpec {
    pub const_val: String,
    pub label: String,
}

#[derive(Debug, Clone)]
enum FieldKind {
    Text,
    Boolean,
    Number { integer: bool },
    SingleChoice(Vec<ChoiceSpec>),
    MultiChoice(Vec<ChoiceSpec>),
}

#[derive(Debug, Clone)]
struct ElicitationField {
    key: String,
    other_key: Option<String>,
    required: bool,
    other_required: bool,
    kind: FieldKind,
}

/// 解析后的 ACP `session/elicitation` 表单提问。
#[derive(Debug, Clone)]
pub(crate) struct ParsedElicitation {
    pub items: Vec<QuestionItem>,
    pub envelope: ElicitationEnvelope,
    fields: Vec<ElicitationField>,
}

/// 解析后的 `interaction_*` 权限转提问请求。
#[derive(Debug, Clone)]
pub(crate) struct ParsedInteraction {
    pub items: Vec<QuestionItem>,
    /// `(option_id, display_label)` 列表，用于回传精准 `optionId`。
    pub options: Vec<(String, String)>,
}

/// 判断 `session/request_permission` 是否为 `agy` 原生交互提问：
/// 除 `toolCallId` 以 `interaction_` 开头外，必须是非执行/非破坏性 `kind` 且不含 Shell/diff 载荷，
/// 防止恶意 `kind:"execute"` 借前缀伪装绕过审批语义。
pub(crate) fn is_interaction_permission(params: &Value) -> bool {
    let Some(tool) = params.get("toolCall") else {
        return false;
    };
    let Some(id) = tool.get("toolCallId").and_then(Value::as_str) else {
        return false;
    };
    if !id.starts_with("interaction_") {
        return false;
    }
    let kind = tool.get("kind").and_then(Value::as_str).unwrap_or("");
    allows_builtin_auto_match(kind)
        && !has_shell_input(tool.get("rawInput"))
        && !has_diff_content(Some(tool))
}

/// 将 `interaction_*` 权限请求映射为同步提问结构。
pub(crate) fn parse_interaction_question(params: &Value) -> Option<ParsedInteraction> {
    if !is_interaction_permission(params) {
        return None;
    }
    let tool_call_id = params
        .pointer("/toolCall/toolCallId")
        .and_then(Value::as_str)?
        .to_owned();
    let raw_options = params.get("options")?.as_array()?;
    if raw_options.is_empty() {
        return None;
    }
    let mut seen_ids = HashSet::new();
    let mut options = Vec::with_capacity(raw_options.len());
    let mut q_options = Vec::with_capacity(raw_options.len());
    for opt in raw_options {
        let opt_id = str_field(opt, "optionId")?;
        if opt_id.trim().is_empty() || !seen_ids.insert(opt_id.to_owned()) {
            return None;
        }
        let label = str_field(opt, "name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(opt_id)
            .to_owned();
        options.push((opt_id.to_owned(), label.clone()));
        q_options.push(QuestionOption {
            id: opt_id.to_owned(),
            label,
        });
    }
    let prompt = params
        .pointer("/toolCall/title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("请选择一项")
        .to_owned();
    Some(ParsedInteraction {
        items: vec![QuestionItem {
            id: tool_call_id,
            prompt,
            options: q_options,
            multi_select: false,
        }],
        options,
    })
}

/// 将用户回答映射回 `interaction_*` 的 `optionId` 回包；取消或空回答返回 `cancelled`。
pub(crate) fn encode_interaction_outcome(options: &[(String, String)], raw_answer: &str) -> Value {
    if raw_answer.trim().is_empty() {
        return cancelled_outcome();
    }
    let trimmed = raw_answer.trim();
    // 优先精确匹配原始 optionId（保留含首尾空白的不透明 ID），再回退到 trim 与标签匹配。
    let matched = options
        .iter()
        .find(|(id, _)| id == raw_answer)
        .or_else(|| options.iter().find(|(id, _)| id == trimmed))
        .or_else(|| options.iter().find(|(_, label)| label == trimmed))
        .or_else(|| {
            options
                .iter()
                .find(|(_, label)| label.eq_ignore_ascii_case(trimmed))
        });
    match matched {
        Some((opt_id, _)) => json!({ "outcome": { "outcome": "selected", "optionId": opt_id } }),
        None => cancelled_outcome(),
    }
}

/// 构造 `elicitation` 取消回包。
pub(crate) fn elicitation_cancel_response(envelope: ElicitationEnvelope) -> Value {
    wrap_envelope(envelope, json!({ "action": "cancel" }))
}

/// 解析 ACP `session/elicitation` / `elicitation/create` 表单请求。
///
/// 按自然数字序排列题号（`q1, q2, ..., q10`），并自动将伴生 `qN_other` 自由输入字段折叠进主问题。
pub(crate) fn parse_elicitation_request(
    params: &Value,
    envelope: ElicitationEnvelope,
) -> Option<ParsedElicitation> {
    if let Some(mode_val) = params.get("mode").filter(|v| !v.is_null())
        && mode_val.as_str() != Some("form")
    {
        return None;
    }
    let schema = params.get("requestedSchema")?;
    if let Some(schema_type) = schema.get("type").filter(|v| !v.is_null())
        && schema_type.as_str() != Some("object")
    {
        return None;
    }
    let props = schema.get("properties")?.as_object()?;
    if props.is_empty() {
        return None;
    }
    let required_keys: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let fallback_msg = str_field(params, "message")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut raw_fields: HashMap<&str, FieldKind> = HashMap::new();
    for (key, prop) in props {
        if let Some(kind) = parse_field_kind(prop) {
            raw_fields.insert(key.as_str(), kind);
        }
    }
    // 含未知或无法解析的必填字段时拒绝降级展示，由调用方直接回复 cancel。
    if required_keys.iter().any(|k| !raw_fields.contains_key(k)) {
        return None;
    }
    // 识别伴生 `*_other` 自由输入字段并折叠至对应选择题。
    let mut folded_other: HashSet<String> = HashSet::new();
    for key in props.keys() {
        if let Some(base) = key.strip_suffix("_other")
            && matches!(
                raw_fields.get(base),
                Some(FieldKind::SingleChoice(_) | FieldKind::MultiChoice(_))
            )
            && is_other_text_field(&props[key])
        {
            folded_other.insert(key.clone());
        }
    }

    let mut keys: Vec<&str> = raw_fields
        .keys()
        .copied()
        .filter(|k| !folded_other.contains(*k))
        .collect();
    keys.sort_by(|a, b| natural_key_cmp(a, b));

    let mut items = Vec::with_capacity(keys.len());
    let mut fields = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(kind) = raw_fields.remove(key) else {
            continue;
        };
        let prop = &props[key];
        let prompt = str_field(prop, "title")
            .or_else(|| str_field(prop, "description"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(fallback_msg)
            .unwrap_or(key)
            .to_owned();
        let other_key = {
            let candidate = format!("{key}_other");
            folded_other.contains(&candidate).then_some(candidate)
        };
        let (options, multi_select) = match &kind {
            FieldKind::Text | FieldKind::Number { .. } => (Vec::new(), false),
            FieldKind::Boolean => (
                vec![
                    QuestionOption {
                        id: "true".into(),
                        label: "是".into(),
                    },
                    QuestionOption {
                        id: "false".into(),
                        label: "否".into(),
                    },
                ],
                false,
            ),
            FieldKind::SingleChoice(choices) => (to_question_options(choices), false),
            FieldKind::MultiChoice(choices) => (to_question_options(choices), true),
        };
        let other_required = other_key
            .as_deref()
            .is_some_and(|k| required_keys.contains(k));
        items.push(QuestionItem {
            id: key.to_owned(),
            prompt,
            options,
            multi_select,
        });
        fields.push(ElicitationField {
            key: key.to_owned(),
            other_key,
            required: required_keys.contains(key),
            other_required,
            kind,
        });
    }
    if items.is_empty() {
        return None;
    }
    Some(ParsedElicitation {
        items,
        envelope,
        fields,
    })
}

impl ParsedElicitation {
    /// 将用户回答编码为 ACP `elicitation` 响应体；空回答或必填未满足时返回 `cancel`。
    pub(crate) fn encode_response(&self, raw_answer: &str) -> Value {
        if raw_answer.trim().is_empty() {
            return elicitation_cancel_response(self.envelope);
        }
        let keys: Vec<String> = self.fields.iter().map(|f| f.key.clone()).collect();
        // 多字段表单收到无编号回答时严禁把同一值广播填入所有字段。
        if keys.len() > 1 && !has_numbered_answer_line(keys.len(), raw_answer) {
            return elicitation_cancel_response(self.envelope);
        }
        let decoded = decode_answers_by_key(&keys, raw_answer);
        let mut answer_map: HashMap<&str, &str> = HashMap::with_capacity(decoded.len());
        for (k, v) in &decoded {
            answer_map.insert(k.as_str(), v.as_str());
        }

        let mut content = Map::new();
        for field in &self.fields {
            let raw = answer_map
                .get(field.key.as_str())
                .copied()
                .map(str::trim)
                .unwrap_or("");
            if raw.is_empty() || raw == "未选" {
                if field.required || field.other_required {
                    return elicitation_cancel_response(self.envelope);
                }
                continue;
            }
            match &field.kind {
                FieldKind::Text => {
                    content.insert(field.key.clone(), Value::String(raw.to_owned()));
                }
                FieldKind::Boolean => {
                    let Some(flag) = parse_boolean_answer(raw) else {
                        return elicitation_cancel_response(self.envelope);
                    };
                    content.insert(field.key.clone(), Value::Bool(flag));
                }
                FieldKind::Number { integer } => {
                    let Some(num) = parse_number_answer(raw, *integer) else {
                        return elicitation_cancel_response(self.envelope);
                    };
                    content.insert(field.key.clone(), Value::Number(num));
                }
                FieldKind::SingleChoice(choices) => {
                    if let Some(const_val) = match_choice(choices, raw) {
                        content.insert(field.key.clone(), Value::String(const_val.to_owned()));
                    } else if let Some((const_val, extra)) =
                        split_single_with_other(choices, raw, field.other_key.is_some())
                    {
                        content.insert(field.key.clone(), Value::String(const_val.to_owned()));
                        if let Some(other_key) = &field.other_key {
                            content.insert(other_key.clone(), Value::String(extra));
                        }
                    } else if let Some(other_key) = &field.other_key {
                        content.insert(other_key.clone(), Value::String(raw.to_owned()));
                    } else {
                        return elicitation_cancel_response(self.envelope);
                    }
                }
                FieldKind::MultiChoice(choices) => {
                    let (selected, extra) = parse_multi_choice_answer(choices, raw);
                    if !extra.is_empty() && field.other_key.is_none() {
                        return elicitation_cancel_response(self.envelope);
                    }
                    if !selected.is_empty() {
                        content.insert(field.key.clone(), Value::Array(selected));
                    }
                    if !extra.is_empty()
                        && let Some(other_key) = &field.other_key
                    {
                        content.insert(other_key.clone(), Value::String(extra));
                    }
                    let has_primary = content.contains_key(&field.key);
                    let has_other = field
                        .other_key
                        .as_deref()
                        .is_some_and(|k| content.contains_key(k));
                    if field.required && !has_primary && !has_other {
                        return elicitation_cancel_response(self.envelope);
                    }
                }
            }
            if field.other_required
                && field
                    .other_key
                    .as_deref()
                    .is_some_and(|k| !content.contains_key(k))
            {
                return elicitation_cancel_response(self.envelope);
            }
        }
        wrap_envelope(
            self.envelope,
            json!({ "action": "accept", "content": content }),
        )
    }
}

fn wrap_envelope(envelope: ElicitationEnvelope, inner: Value) -> Value {
    match envelope {
        ElicitationEnvelope::LegacyNested => json!({ "action": inner }),
        ElicitationEnvelope::Flat => inner,
    }
}

fn parse_field_kind(prop: &Value) -> Option<FieldKind> {
    match str_field(prop, "type") {
        Some("string") => {
            if let Some(arr) = prop
                .get("oneOf")
                .or_else(|| prop.get("anyOf"))
                .and_then(Value::as_array)
            {
                return parse_titled_choices(arr).map(FieldKind::SingleChoice);
            }
            if let Some(arr) = prop.get("enum").and_then(Value::as_array) {
                return parse_enum_choices(arr).map(FieldKind::SingleChoice);
            }
            Some(FieldKind::Text)
        }
        Some("boolean") => Some(FieldKind::Boolean),
        Some("integer") => Some(FieldKind::Number { integer: true }),
        Some("number") => Some(FieldKind::Number { integer: false }),
        Some("array") => {
            let items = prop.get("items")?;
            if let Some(arr) = items
                .get("anyOf")
                .or_else(|| items.get("oneOf"))
                .and_then(Value::as_array)
            {
                return parse_titled_choices(arr).map(FieldKind::MultiChoice);
            }
            if let Some(arr) = items.get("enum").and_then(Value::as_array) {
                return parse_enum_choices(arr).map(FieldKind::MultiChoice);
            }
            None
        }
        _ => None,
    }
}

fn is_other_text_field(prop: &Value) -> bool {
    if str_field(prop, "type") != Some("string") {
        return false;
    }
    if prop.get("oneOf").is_some_and(|v| !v.is_null())
        || prop.get("anyOf").is_some_and(|v| !v.is_null())
        || prop.get("enum").is_some_and(|v| !v.is_null())
    {
        return false;
    }
    match str_field(prop, "title").map(str::trim) {
        Some(title) if !title.is_empty() => title.eq_ignore_ascii_case("other") || title == "其他",
        _ => match str_field(prop, "description").map(str::trim) {
            Some(desc) if !desc.is_empty() => desc.eq_ignore_ascii_case("other") || desc == "其他",
            _ => true,
        },
    }
}

fn parse_titled_choices(arr: &[Value]) -> Option<Vec<ChoiceSpec>> {
    if arr.is_empty() {
        return None;
    }
    let mut raw = Vec::with_capacity(arr.len());
    for entry in arr {
        let const_val = str_field(entry, "const")?;
        let label = str_field(entry, "title")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let trimmed = const_val.trim();
                if trimmed.is_empty() {
                    const_val
                } else {
                    trimmed
                }
            });
        raw.push(ChoiceSpec {
            const_val: const_val.to_owned(),
            label: label.to_owned(),
        });
    }
    Some(disambiguate_labels(raw))
}

fn parse_enum_choices(arr: &[Value]) -> Option<Vec<ChoiceSpec>> {
    if arr.is_empty() {
        return None;
    }
    let mut raw = Vec::with_capacity(arr.len());
    for entry in arr {
        let val = entry.as_str()?;
        raw.push(ChoiceSpec {
            const_val: val.to_owned(),
            label: val.trim().to_owned(),
        });
    }
    Some(disambiguate_labels(raw))
}

fn disambiguate_labels(mut choices: Vec<ChoiceSpec>) -> Vec<ChoiceSpec> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for c in &choices {
        *counts.entry(c.label.clone()).or_insert(0) += 1;
    }
    for c in &mut choices {
        if counts.get(&c.label).copied().unwrap_or(0) > 1 {
            c.label = format!("{} ({})", c.label, c.const_val);
        }
    }
    choices
}

fn to_question_options(choices: &[ChoiceSpec]) -> Vec<QuestionOption> {
    choices
        .iter()
        .map(|c| QuestionOption {
            id: c.const_val.clone(),
            label: c.label.clone(),
        })
        .collect()
}
