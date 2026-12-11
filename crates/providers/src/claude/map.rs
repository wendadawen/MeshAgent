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
    /// 最近一次模型调用的水位与尚未流完的单次请求用量。
    last_context_used: Option<u64>,
    stream_active: bool,
    stream_usage: Option<TurnUsage>,
    model: Option<String>,
}

impl ClaudeTurnParser {
    pub(crate) fn new(existing_external_id: Option<String>) -> Self {
        Self {
            last_session_id: existing_external_id,
            streamed_text: false,
            started_tools: HashSet::new(),
            ..Self::default()
        }
    }

    pub(crate) fn reset_turn(&mut self) {
        self.streamed_text = false;
        self.started_tools.clear();
        self.last_context_used = None;
        self.stream_active = false;
        self.stream_usage = None;
        self.model = None;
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
        if msg.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            self.last_context_used = None;
            self.stream_usage = None;
            return vec![DriverEvent::ContextCompacted];
        }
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
                self.stream_active = true;
                self.stream_usage = None;
                let Some(message) = event.get("message") else {
                    return Vec::new();
                };
                self.record_model(message);
                self.observe_stream_usage(message.get("usage"));
                self.emit_stream_context()
            }
            "message_delta" => {
                self.observe_stream_usage(event.get("usage"));
                Vec::new()
            }
            "message_stop" => {
                self.stream_active = false;
                let result = self.emit_stream_context();
                self.stream_usage = None;
                result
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
        let Some(message) = msg.get("message") else {
            return Vec::new();
        };
        if message.get("model").and_then(Value::as_str) == Some("<synthetic>") {
            return Vec::new();
        }
        self.record_model(message);
        let mut out = if self.stream_active {
            self.observe_stream_usage(message.get("usage"));
            Vec::new()
        } else {
            message
                .get("usage")
                .and_then(|usage| parse_usage(usage, None))
                .filter(|usage| usage.input_tokens != 0)
                .and_then(|usage| self.emit_context(usage.total_tokens))
                .into_iter()
                .collect()
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return out;
        };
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

    fn record_model(&mut self, message: &Value) {
        if let Some(model) = message.get("model").and_then(Value::as_str)
            && !model.is_empty()
            && model != "<synthetic>"
        {
            self.model = Some(model.to_owned());
        }
    }

    fn observe_stream_usage(&mut self, usage: Option<&Value>) {
        let Some(raw) = usage else { return };
        let current = self.stream_usage.get_or_insert_with(TurnUsage::default);
        let read = current.cache_read_tokens;
        let created = current.cache_creation_tokens;
        let input = current
            .input_tokens
            .saturating_sub(read.saturating_add(created));
        // 流式后续帧可分别补报各字段，计数在单次请求内只前进。
        let count = |field, previous| {
            raw.get(field)
                .and_then(Value::as_u64)
                .map_or(previous, |next| next.max(previous))
        };
        current.cache_read_tokens = count("cache_read_input_tokens", read);
        current.cache_creation_tokens = count("cache_creation_input_tokens", created);
        current.input_tokens = count("input_tokens", input)
            .saturating_add(current.cache_read_tokens)
            .saturating_add(current.cache_creation_tokens);
        current.output_tokens = count("output_tokens", current.output_tokens);
        current.total_tokens = current.input_tokens.saturating_add(current.output_tokens);
    }

    fn emit_stream_context(&mut self) -> Vec<DriverEvent> {
        self.stream_usage
            .as_ref()
            .filter(|usage| usage.input_tokens != 0)
            .map(|usage| usage.total_tokens)
            .and_then(|used| self.emit_context(used))
            .into_iter()
            .collect()
    }

    fn emit_context(&mut self, used: u64) -> Option<DriverEvent> {
        if self.last_context_used == Some(used) {
            return None;
        }
        self.last_context_used = Some(used);
        Some(DriverEvent::ContextUpdated { used, limit: None })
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
        let mut out = self.emit_stream_context();
        let cost_counter_usd_micros = msg
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1_000_000.0).round() as u64);
        let usage = msg
            .get("usage")
            .and_then(|u| parse_usage(u, cost_counter_usd_micros))
            .or_else(|| {
                cost_counter_usd_micros.map(|counter| TurnUsage {
                    cost_counter_usd_micros: Some(counter),
                    ..TurnUsage::default()
                })
            });
        if let Some(limit) = parse_context_window(msg, self.model.as_deref()) {
            out.push(match self.last_context_used {
                Some(used) => DriverEvent::ContextUpdated {
                    used,
                    limit: Some(limit),
                },
                None => DriverEvent::ContextWindow { limit },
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

fn parse_usage(usage: &Value, cost_counter_usd_micros: Option<u64>) -> Option<TurnUsage> {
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
    (total > 0 || cost_counter_usd_micros.is_some()).then_some(TurnUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        cost_usd_micros: None,
        cost_counter_usd_micros,
    })
}

fn parse_context_window(msg: &Value, model: Option<&str>) -> Option<u64> {
    let models = msg.get("modelUsage")?.as_object()?;
    let usage = model.and_then(|id| models.get(id)).or_else(|| {
        (models.len() == 1)
            .then(|| models.values().next())
            .flatten()
    })?;
    usage
        .get("contextWindow")
        .or_else(|| usage.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
}

#[cfg(test)]
#[path = "map_tests.rs"]
mod tests;
