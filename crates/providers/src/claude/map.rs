//! Claude Code 双向 `stream-json` 事件映射（原文落库、零 I/O，可独立单测）。

use std::collections::HashSet;

use mesh_protocol::TurnUsage;
use serde_json::Value;

use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::traits::DriverEvent;

/// 单轮结束摘要：`(ok, error, usage)`。
pub(crate) type TurnOutcome = (bool, Option<String>, Option<TurnUsage>);

#[derive(Default)]
pub(crate) struct ClaudeTurnParser {
    last_session_id: Option<String>,
    streamed_text: bool,
    started_tools: HashSet<String>,
    /// 最近一次单步 `assistant.message.usage` 上报的真实上下文水位（避免用整轮多步累加的 `result.usage` 误报）。
    last_context_used: Option<u64>,
}

impl ClaudeTurnParser {
    pub(crate) fn new(existing_external_id: Option<String>) -> Self {
        Self {
            last_session_id: existing_external_id,
            streamed_text: false,
            started_tools: HashSet::new(),
            last_context_used: None,
        }
    }

    pub(crate) fn reset_turn(&mut self) {
        self.streamed_text = false;
        self.started_tools.clear();
        self.last_context_used = None;
    }

    pub(crate) fn push(&mut self, msg: &Value) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        // 忽略 Claude Code 子代理（Task/Agent）透传的内部事件，避免其小上下文覆盖主会话水位或混入正文。
        if msg
            .get("parent_tool_use_id")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            return (Vec::new(), None);
        }
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "system" => (self.on_system(msg), None),
            "stream_event" => (self.on_stream_event(msg), None),
            "assistant" => (self.on_assistant(msg), None),
            "user" => (self.on_user(msg), None),
            "result" => self.on_result(msg),
            _ => (Vec::new(), None),
        }
    }

    fn on_system(&mut self, msg: &Value) -> Vec<DriverEvent> {
        if msg.get("subtype").and_then(Value::as_str) != Some("init") {
            return Vec::new();
        }
        let Some(sid) = msg
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Vec::new();
        };
        if self.last_session_id.as_deref() == Some(sid) {
            return Vec::new();
        }
        self.last_session_id = Some(sid.to_string());
        vec![DriverEvent::ExternalId {
            external_id: sid.to_string(),
        }]
    }

    fn on_stream_event(&mut self, msg: &Value) -> Vec<DriverEvent> {
        let Some(event) = msg.get("event") else {
            return Vec::new();
        };
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                // 每条新的 assistant 消息重置流式标记，防止同轮多步工具调用后吞掉非流式正文。
                self.streamed_text = false;
                Vec::new()
            }
            "content_block_delta" => {
                let Some(delta) = event.get("delta") else {
                    return Vec::new();
                };
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => delta
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|text| {
                            self.streamed_text = true;
                            vec![DriverEvent::TextDelta {
                                text: text.to_string(),
                            }]
                        })
                        .unwrap_or_default(),
                    "thinking_delta" => delta
                        .get("thinking")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|text| {
                            vec![DriverEvent::ThinkingDelta {
                                text: text.to_string(),
                            }]
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                }
            }
            "content_block_start" => {
                let Some(block) = event.get("content_block") else {
                    return Vec::new();
                };
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    return Vec::new();
                }
                // 流式块起手时 `input` 通常为空对象 `{}`，待随后的完整 `assistant` 块携真实入参再发射，
                // 避免把真实命令/路径入参静默吞掉。
                let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
                if input_summary.is_empty() {
                    return Vec::new();
                }
                self.emit_tool_started(block)
            }
            _ => Vec::new(),
        }
    }

    fn on_assistant(&mut self, msg: &Value) -> Vec<DriverEvent> {
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(u) = msg
            .get("message")
            .and_then(|m| m.get("usage"))
            .and_then(|u| parse_usage(u, None))
            && u.total_tokens > 0
        {
            self.last_context_used = Some(u.total_tokens);
            out.push(DriverEvent::ContextUpdated {
                used: u.total_tokens,
                limit: None,
            });
        }
        for block in content {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" if !self.streamed_text => {
                    if let Some(text) = block
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(DriverEvent::TextDelta {
                            text: text.to_string(),
                        });
                    }
                }
                "tool_use" => out.extend(self.emit_tool_started(block)),
                _ => {}
            }
        }
        if out
            .iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { .. }))
        {
            self.streamed_text = true;
        }
        out
    }

    fn on_user(&self, msg: &Value) -> Vec<DriverEvent> {
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let call_id = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let ok = block.get("is_error").and_then(Value::as_bool) != Some(true);
            let output = extract_tool_result_text(block.get("content"))
                .map(|s| truncate_chars(&s, TOOL_PAYLOAD_GUARD_CHARS))
                .unwrap_or_default();
            out.push(DriverEvent::ToolFinished {
                call_id,
                ok,
                output_summary: output,
                input_summary: None,
            });
        }
        out
    }

    fn on_result(&mut self, msg: &Value) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        let mut out = Vec::new();
        let cost_usd_micros = msg
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1_000_000.0).round() as u64);
        let usage = msg
            .get("usage")
            .and_then(|u| parse_usage(u, cost_usd_micros));
        let limit = parse_context_window(msg);
        let context_used = self
            .last_context_used
            .or_else(|| usage.as_ref().map(|u| u.total_tokens))
            .unwrap_or(0);
        if context_used > 0 && (self.last_context_used.is_none() || limit.is_some()) {
            out.push(DriverEvent::ContextUpdated {
                used: context_used,
                limit,
            });
        }
        let is_err = msg.get("is_error").and_then(Value::as_bool) == Some(true)
            || msg
                .get("subtype")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "error" || s.starts_with("error_"));
        let text = msg
            .get("result")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                is_err.then(|| {
                    msg.get("errors")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join("；")
                        })
                        .filter(|s| !s.is_empty())
                })?
            });
        if !is_err
            && !self.streamed_text
            && let Some(ref body) = text
        {
            self.streamed_text = true;
            out.push(DriverEvent::TextDelta { text: body.clone() });
        }
        let finish = if is_err {
            (false, text, usage)
        } else {
            (true, None, usage)
        };
        (out, Some(finish))
    }

    fn emit_tool_started(&mut self, block: &Value) -> Vec<DriverEvent> {
        let call_id = block
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        if !self.started_tools.insert(call_id.clone()) {
            return Vec::new();
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
        vec![DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        }]
    }
}

pub(crate) fn summarize_input(input: &Value) -> String {
    for key in [
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "description",
    ] {
        if let Some(text) = input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return truncate_chars(text, TOOL_PAYLOAD_GUARD_CHARS);
        }
    }
    let raw = input.to_string();
    if raw == "{}" || raw == "null" {
        String::new()
    } else {
        truncate_chars(&raw, TOOL_PAYLOAD_GUARD_CHARS)
    }
}

fn extract_tool_result_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => (!text.trim().is_empty()).then(|| text.trim().to_string()),
        Value::Array(items) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                        .map(str::trim)
                })
                .filter(|s| !s.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn parse_usage(usage: &Value, cost_usd_micros: Option<u64>) -> Option<TurnUsage> {
    let raw_input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input = raw_input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = input.saturating_add(output);
    (total > 0 || cost_usd_micros.is_some()).then_some(TurnUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        cost_usd_micros,
    })
}

fn parse_context_window(msg: &Value) -> Option<u64> {
    msg.get("modelUsage")
        .and_then(Value::as_object)?
        .values()
        .filter_map(|v| {
            v.get("contextWindow")
                .or_else(|| v.get("context_window"))
                .and_then(Value::as_u64)
        })
        .filter(|&n| n > 0)
        .max()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_claude_streaming_deltas_tools_and_error_results() {
        let mut parser = ClaudeTurnParser::new(None);
        let (init, _) = parser.push(&json!({
            "type": "system",
            "subtype": "init",
            "session_id": "sid-1"
        }));
        assert!(
            matches!(init.as_slice(), [DriverEvent::ExternalId { external_id }] if external_id == "sid-1")
        );

        let (text, _) = parser.push(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "你好" } }
        }));
        assert!(matches!(text.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));

        // 流式起手空 input 不得吞掉随后 assistant 块里的完整工具参数
        let (empty_tool, _) = parser.push(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_start", "content_block": { "type": "tool_use", "id": "tu-1", "name": "Bash", "input": {} } }
        }));
        assert!(empty_tool.is_empty());
        let (full_tool, _) = parser.push(&json!({
            "type": "assistant",
            "message": { "content": [{ "type": "tool_use", "id": "tu-1", "name": "Bash", "input": { "command": "ls -la" } }] }
        }));
        assert!(matches!(
            full_tool.as_slice(),
            [DriverEvent::ToolStarted { call_id, name, input_summary }]
                if call_id == "tu-1" && name == "Bash" && input_summary == "ls -la"
        ));

        let (res_events, finish) = parser.push(&json!({
            "type": "result",
            "is_error": true,
            "result": "认证失败",
            "usage": {
                "input_tokens": 10,
                "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 5,
                "output_tokens": 5
            },
            "modelUsage": { "claude-sonnet": { "contextWindow": 200000 } }
        }));
        assert!(matches!(
            res_events.as_slice(),
            [DriverEvent::ContextUpdated {
                used: 60,
                limit: Some(200000)
            }]
        ));
        assert_eq!(
            finish,
            Some((
                false,
                Some("认证失败".into()),
                Some(TurnUsage {
                    input_tokens: 55,
                    output_tokens: 5,
                    total_tokens: 60,
                    cache_read_tokens: 40,
                    cache_creation_tokens: 5,
                    cost_usd_micros: None,
                })
            ))
        );
    }
}
