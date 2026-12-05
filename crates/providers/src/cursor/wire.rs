//! Cursor `stream-json` 行解析，含 Grok 4.7 缺少时间戳时的正文兜底。

use serde_json::Value;

use crate::traits::DriverEvent;

/// 单轮 NDJSON 解析状态。
pub(crate) struct WireParser {
    session_ready: bool,
    text_emitted: bool,
    closed: bool,
}

impl WireParser {
    pub(crate) fn new(session_ready: bool) -> Self {
        Self {
            session_ready,
            text_emitted: false,
            closed: false,
        }
    }

    /// 解析一行。第二个返回值表示本轮已收到 `result`，调用方应尽快结束子进程。
    pub(crate) fn push_line(&mut self, line: &str) -> (Vec<DriverEvent>, bool) {
        let line = line.trim();
        if line.is_empty() || self.closed {
            return (Vec::new(), self.closed);
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return (Vec::new(), false);
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let events = match kind {
            "system" => self.on_system(&value),
            "thinking" => thinking_events(&value),
            "assistant" => self.on_assistant(&value),
            "tool_call" => tool_events(&value),
            "result" => {
                self.closed = true;
                self.on_result(&value)
            }
            _ => Vec::new(),
        };
        (events, self.closed)
    }

    fn on_system(&mut self, value: &Value) -> Vec<DriverEvent> {
        if value.get("subtype").and_then(Value::as_str) != Some("init") || self.session_ready {
            return Vec::new();
        }
        let Some(id) = value
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Vec::new();
        };
        self.session_ready = true;
        vec![DriverEvent::ExternalId {
            external_id: id.to_string(),
        }]
    }

    fn on_assistant(&mut self, value: &Value) -> Vec<DriverEvent> {
        let text = assistant_text(value);
        if text.is_empty() {
            return Vec::new();
        }
        let streaming =
            field_present(value, "timestamp_ms") && !field_present(value, "model_call_id");
        if streaming || !self.text_emitted {
            self.text_emitted = true;
            vec![DriverEvent::TextDelta { text }]
        } else {
            Vec::new()
        }
    }

    fn on_result(&mut self, value: &Value) -> Vec<DriverEvent> {
        let mut events = Vec::new();
        let failed = is_error(value);
        if !failed
            && !self.text_emitted
            && let Some(text) = value
                .get("result")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        {
            self.text_emitted = true;
            events.push(DriverEvent::TextDelta {
                text: text.to_string(),
            });
        }
        if let Some(update) = context_update(value) {
            events.push(update);
        }
        if failed {
            events.push(DriverEvent::TurnFinished {
                ok: false,
                error: Some(error_text(value)),
            });
        } else {
            events.push(DriverEvent::TurnFinished {
                ok: true,
                error: None,
            });
        }
        events
    }
}

fn thinking_events(value: &Value) -> Vec<DriverEvent> {
    let text = thinking_text(value);
    if text.is_empty() {
        Vec::new()
    } else {
        vec![DriverEvent::ThinkingDelta { text }]
    }
}

fn tool_events(value: &Value) -> Vec<DriverEvent> {
    let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
    let call_id =
        first_string(value, &["call_id", "tool_call_id", "id"]).unwrap_or_else(|| "call".into());
    let nested = nested_tool(value);
    let name = first_string(value, &["name", "tool_name"])
        .or_else(|| nested.as_ref().map(|(key, _)| normalize_tool_name(key)))
        .filter(|item| !item.is_empty())
        .unwrap_or_else(|| "tool".into());
    let call = nested.as_ref().map(|(_, inner)| *inner);
    match subtype {
        "started" => vec![DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary: started_summary(value, call),
        }],
        "completed" => {
            let (ok, output_summary) = completed_summary(value, call);
            vec![DriverEvent::ToolFinished {
                call_id,
                ok,
                output_summary,
            }]
        }
        _ => Vec::new(),
    }
}

fn assistant_text(value: &Value) -> String {
    value.get("message").map(message_text).unwrap_or_default()
}

fn thinking_text(value: &Value) -> String {
    if let Some(text) = first_string(value, &["text", "delta"]) {
        return text;
    }
    if let Some(message) = value.get("message") {
        let text = message_text(message);
        if !text.is_empty() {
            return text;
        }
    }
    value.get("content").map(message_text).unwrap_or_default()
}

fn message_text(value: &Value) -> String {
    let content = value.get("content").unwrap_or(value);
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let mut acc = String::new();
            for item in items {
                if let Some(text) = block_text(item) {
                    acc.push_str(&text);
                }
            }
            acc
        }
        _ => String::new(),
    }
}

fn block_text(item: &Value) -> Option<String> {
    match item {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => {
            let kind = map.get("type").and_then(Value::as_str).unwrap_or("text");
            if kind == "thinking" || kind == "reasoning" {
                return None;
            }
            map.get("text").and_then(Value::as_str).map(str::to_string)
        }
        _ => None,
    }
}

fn nested_tool(value: &Value) -> Option<(String, &Value)> {
    let obj = value.get("tool_call")?.as_object()?;
    // 跳过 hookAdditionalContexts / toolCallId / startedAtMs 等元数据字段，定位真正的 *ToolCall 对象。
    if let Some((key, inner)) = obj
        .iter()
        .find(|(key, inner)| inner.is_object() && key.ends_with("ToolCall"))
    {
        return Some((key.clone(), inner));
    }
    obj.iter()
        .find(|(_, inner)| inner.is_object())
        .map(|(key, inner)| (key.clone(), inner))
}

fn started_summary(value: &Value, call: Option<&Value>) -> String {
    if let Some(text) = first_string(value, &["summary", "description", "input_summary"]) {
        return truncate(&text, 160);
    }
    let Some(call) = call else {
        return String::new();
    };
    if let Some(text) = first_string(call, &["description", "summary"]) {
        return truncate(&text, 160);
    }
    if let Some(args) = call.get("args").or_else(|| call.get("input")) {
        if let Some(text) = first_string(args, &["command", "cmd", "path", "file"]) {
            return truncate(&text, 160);
        }
        return truncate(&args.to_string(), 160);
    }
    String::new()
}

fn completed_summary(value: &Value, call: Option<&Value>) -> (bool, String) {
    if let Some(ok) = value.get("ok").and_then(Value::as_bool) {
        let summary = first_string(value, &["output_summary", "summary", "output"])
            .unwrap_or_else(|| if ok { "完成".into() } else { "失败".into() });
        return (ok, truncate(&summary, 160));
    }
    let Some(call) = call else {
        return (true, "完成".into());
    };
    if let Some(result) = call.get("result") {
        if let Some(success) = result.get("success") {
            return (true, truncate(&value_brief(success), 160));
        }
        if let Some(err) = result.get("error").or_else(|| result.get("failure")) {
            return (false, truncate(&value_brief(err), 160));
        }
    }
    if let Some(ok) = call.get("ok").and_then(Value::as_bool) {
        return (ok, if ok { "完成".into() } else { "失败".into() });
    }
    (true, "完成".into())
}

fn context_update(value: &Value) -> Option<DriverEvent> {
    let usage = value.get("usage")?;
    let input = json_u64_keys(usage, &["inputTokens", "input_tokens"]);
    let output = json_u64_keys(usage, &["outputTokens", "output_tokens"]);
    let total = json_u64_keys(usage, &["totalTokens", "total_tokens"]);
    let used = total.or(match (input, output) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    })?;
    let limit = json_u64_keys(
        usage,
        &[
            "limit",
            "contextLimit",
            "context_limit",
            "maxTokens",
            "max_tokens",
        ],
    );
    Some(DriverEvent::ContextUpdated { used, limit })
}

fn is_error(value: &Value) -> bool {
    value
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || value.get("subtype").and_then(Value::as_str) == Some("error")
}

fn error_text(value: &Value) -> String {
    if let Some(text) = nested_string(value.get("error")) {
        return text;
    }
    if let Some(text) = value
        .get("result")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return text.to_string();
    }
    "Cursor CLI 返回错误".into()
}

fn nested_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Object(map) => map
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn value_brief(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return if text.is_empty() {
            "完成".into()
        } else {
            text.to_string()
        };
    }
    if let Some(text) = first_string(value, &["stdout", "content", "message", "output"]) {
        return text;
    }
    let raw = value.to_string();
    if raw == "null" || raw == "{}" {
        "完成".into()
    } else {
        raw
    }
}

fn normalize_tool_name(name: &str) -> String {
    name.strip_suffix("ToolCall").unwrap_or(name).to_string()
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
    }
    None
}

fn field_present(value: &Value, key: &str) -> bool {
    !matches!(value.get(key), None | Some(Value::Null))
}

fn json_u64_keys(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(json_u64))
}

fn json_u64(value: &Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    if let Some(number) = value.as_i64()
        && number >= 0
    {
        return Some(number as u64);
    }
    let number = value.as_f64()?;
    if number >= 0.0 && number.is_finite() {
        Some(number as u64)
    } else {
        None
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(session_ready: bool, lines: &[&str]) -> Vec<DriverEvent> {
        let mut parser = WireParser::new(session_ready);
        let mut events = Vec::new();
        for line in lines {
            let (batch, _) = parser.push_line(line);
            events.extend(batch);
        }
        events
    }

    fn texts(events: &[DriverEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn streams_deltas_and_skips_duplicate_snapshot() {
        let events = feed(
            false,
            &[
                r#"{"type":"system","subtype":"init","session_id":"sess-9"}"#,
                r#"{"type":"thinking","text":"先想一下"}"#,
                r#"{"type":"assistant","timestamp_ms":10,"message":{"content":[{"type":"text","text":"你"}]}}"#,
                r#"{"type":"assistant","timestamp_ms":11,"message":{"content":[{"type":"text","text":"好"}]}}"#,
                r#"{"type":"assistant","model_call_id":"mc","timestamp_ms":12,"message":{"content":[{"type":"text","text":"你好"}]}}"#,
                r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"ls"},"description":"列出目录"}}}"#,
                r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"result":{"success":{"stdout":"a"}}}}}"#,
                r#"{"type":"result","is_error":false,"result":"不应重复","usage":{"inputTokens":1,"outputTokens":2,"totalTokens":9}}"#,
            ],
        );
        assert!(
            matches!(&events[0], DriverEvent::ExternalId { external_id } if external_id == "sess-9")
        );
        assert!(matches!(&events[1], DriverEvent::ThinkingDelta { text } if text == "先想一下"));
        assert_eq!(texts(&events), vec!["你", "好"]);
        assert!(events.iter().any(|event| matches!(event, DriverEvent::ToolStarted { call_id, name, input_summary, .. } if call_id == "c1" && name == "shell" && input_summary == "列出目录")));
        assert!(events.iter().any(|event| matches!(event, DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. } if call_id == "c1" && output_summary == "a")));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DriverEvent::ContextUpdated { used: 9, .. }))
        );
        assert!(matches!(
            events.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                error: None
            })
        ));
    }

    #[test]
    fn grok_without_timestamp_is_not_swallowed() {
        let with_call = feed(
            true,
            &[
                r#"{"type":"assistant","model_call_id":"mc-1","message":{"content":[{"type":"text","text":"你好，我是 Grok"}]}}"#,
            ],
        );
        assert_eq!(texts(&with_call), vec!["你好，我是 Grok"]);
        let plain = feed(
            true,
            &[r#"{"type":"assistant","message":{"content":[{"type":"text","text":"兜底正文"}]}}"#],
        );
        assert_eq!(texts(&plain), vec!["兜底正文"]);
        assert!(
            !with_call
                .iter()
                .any(|event| matches!(event, DriverEvent::ExternalId { .. }))
        );
    }

    #[test]
    fn result_error_usage_and_text_fallback() {
        let failed = feed(
            true,
            &[
                r#"{"type":"result","is_error":true,"error":"配额不足","usage":{"input_tokens":3,"output_tokens":4}}"#,
            ],
        );
        assert!(
            failed
                .iter()
                .any(|event| matches!(event, DriverEvent::ContextUpdated { used: 7, .. }))
        );
        assert!(
            matches!(failed.last(), Some(DriverEvent::TurnFinished { ok: false, error: Some(message) }) if message == "配额不足")
        );

        let fallback = feed(
            true,
            &[r#"{"type":"result","is_error":false,"result":"只有最终结果"}"#],
        );
        assert_eq!(texts(&fallback), vec!["只有最终结果"]);
        assert!(matches!(
            fallback.last(),
            Some(DriverEvent::TurnFinished {
                ok: true,
                error: None
            })
        ));
    }

    #[test]
    fn tool_failure_marks_not_ok() {
        let events = feed(
            true,
            &[
                r#"{"type":"tool_call","subtype":"completed","call_id":"c2","name":"shell","tool_call":{"shellToolCall":{"result":{"error":{"message":"boom"}}}}}"#,
            ],
        );
        assert!(
            matches!(events.first(), Some(DriverEvent::ToolFinished { ok: false, output_summary, .. }) if output_summary.contains("boom"))
        );
    }

    #[test]
    fn skips_tool_call_metadata_fields() {
        let events = feed(
            true,
            &[
                r#"{"type":"tool_call","subtype":"started","call_id":"c3","tool_call":{"hookAdditionalContexts":[],"startedAtMs":"1","toolCallId":"c3","shellToolCall":{"args":{"command":"ls -1"},"description":"List files"}}}"#,
                r#"{"type":"tool_call","subtype":"completed","call_id":"c3","tool_call":{"completedAtMs":"2","hookAdditionalContexts":[],"startedAtMs":"1","toolCallId":"c3","shellToolCall":{"result":{"success":{"stdout":"Cargo.toml"}}}}}"#,
            ],
        );
        assert!(matches!(
            events.first(),
            Some(DriverEvent::ToolStarted {
                name,
                input_summary,
                ..
            }) if name == "shell" && input_summary == "List files"
        ));
        assert!(matches!(
            events.get(1),
            Some(DriverEvent::ToolFinished {
                ok: true,
                output_summary,
                ..
            }) if output_summary == "Cargo.toml"
        ));
    }
}
