//! Claude Code 双向 `stream-json` 事件映射（原文落库、零 I/O，可独立单测）。

use crate::json_util::{join_content_text, str_field, text_part};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mesh_protocol::{MAX_TURN_INFERENCES, TurnInference, TurnUsage};
use serde_json::Value;

use crate::claude::result_class::{ResultClassification, classify_result};
use crate::claude::stream::{ActiveStream, TextOutput, is_abandoned_stop, message_id};
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::traits::DriverEvent;

/// 单轮结束摘要：`(ok, error, usage)`。
pub(crate) type TurnOutcome = (bool, Option<String>, Option<TurnUsage>);

#[derive(Default)]
pub(crate) struct ClaudeTurnParser {
    last_session_id: Option<String>,
    output: TextOutput,
    /// 原生结果标识跨轮保留，迟到的重复结果不得消耗新轮。
    consumed_results: HashSet<String>,
    started_tools: HashSet<String>,
    /// 记录本轮 `Edit`/`MultiEdit`/`Write` 预生成的兜底 unified diff，供工具完成缺少 `structuredPatch` 时补齐。
    pending_edit_diffs: HashMap<String, String>,
    /// 最近一次流式异常收口（无 `message_delta` 且未收到 `assistant`）的在途字数，遇 `api_retry` 时回滚。
    unconfirmed_draft: Option<ActiveStream>,
    /// 最近一次已落定正文，防止 `result` 回退重复输出相同内容。
    last_committed_text: Option<String>,
    /// 最近一次模型调用的水位与尚未流完的单次请求观测态。
    last_context_used: Option<u64>,
    active_stream: Option<ActiveStream>,
    inferences: Vec<TurnInference>,
    model: Option<String>,
    compacting: bool,
    compaction_emitted: bool,
    last_compact_uuid: Option<String>,
    last_result_meta: ResultClassification,
}

impl ClaudeTurnParser {
    pub(crate) fn new(existing_external_id: Option<String>) -> Self {
        Self {
            last_session_id: existing_external_id,
            ..Self::default()
        }
    }

    pub(crate) fn clear_session_id(&mut self) {
        self.last_session_id = None;
    }

    pub(super) fn take_result_meta(&mut self) -> ResultClassification {
        std::mem::take(&mut self.last_result_meta)
    }

    #[cfg(test)]
    pub(crate) fn is_compacting(&self) -> bool {
        self.compacting
    }

    pub(crate) fn reset_turn(&mut self) {
        self.output = TextOutput::default();
        self.started_tools.clear();
        self.pending_edit_diffs.clear();
        self.unconfirmed_draft = None;
        self.last_committed_text = None;
        self.last_context_used = None;
        self.active_stream = None;
        self.inferences.clear();
        self.model = None;
        self.compacting = false;
        self.compaction_emitted = false;
        self.last_result_meta = ResultClassification::default();
    }

    fn abort_active_or_unconfirmed(&mut self) -> Vec<DriverEvent> {
        self.active_stream
            .take()
            .or(self.unconfirmed_draft.take())
            .map(|step| self.output.rollback(&step))
            .unwrap_or_default()
    }

    pub(crate) fn push(&mut self, msg: &Value) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        self.push_at(msg, Instant::now())
    }

    fn push_at(&mut self, msg: &Value, now: Instant) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        // 忽略 Claude Code 子代理（Task/Agent）透传的内部事件，避免其小上下文覆盖主会话水位或混入正文。
        if msg
            .get("parent_tool_use_id")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            return (Vec::new(), None);
        }
        let kind = str_field(msg, "type").unwrap_or("");
        match kind {
            "system" => (self.on_system(msg), None),
            "stream_event" => (self.on_stream_event(msg, now), None),
            "assistant" => (self.on_assistant(msg), None),
            "user" => (self.on_user(msg), None),
            "result" => self.on_result(msg),
            _ => (Vec::new(), None),
        }
    }

    fn on_system(&mut self, msg: &Value) -> Vec<DriverEvent> {
        match str_field(msg, "subtype").unwrap_or("") {
            "api_retry" => return self.abort_active_or_unconfirmed(),
            "status" => {
                if str_field(msg, "status") == Some("compacting") {
                    if !self.compacting {
                        self.compacting = true;
                        self.compaction_emitted = false;
                    }
                } else {
                    self.compacting = false;
                }
                return Vec::new();
            }
            "compact_boundary" => {
                self.last_context_used = None;
                self.active_stream = None;
                self.unconfirmed_draft = None;
                self.compacting = false;
                let uuid = str_field(msg, "uuid").filter(|s| !s.is_empty());
                let is_dup = match uuid {
                    Some(id) => self.last_compact_uuid.as_deref() == Some(id),
                    None => self.compaction_emitted,
                };
                if is_dup {
                    return Vec::new();
                }
                self.compaction_emitted = true;
                if let Some(id) = uuid {
                    self.last_compact_uuid = Some(id.to_owned());
                }
                return vec![DriverEvent::ContextCompacted];
            }
            "init" => {}
            _ => return Vec::new(),
        }
        let Some(sid) = str_field(msg, "session_id").filter(|id| !id.is_empty()) else {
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

    fn on_stream_event(&mut self, msg: &Value, now: Instant) -> Vec<DriverEvent> {
        let Some(event) = msg.get("event") else {
            return Vec::new();
        };
        match str_field(event, "type").unwrap_or("") {
            "message_start" => {
                // 若上一条流式响应从未收到结束原因或确认快照就重起，先回滚未落定草稿。
                let mut out = if let Some(prev) = self.active_stream.take()
                    && !prev.has_stop_reason
                {
                    self.output.rollback(&prev)
                } else {
                    Vec::new()
                };
                self.unconfirmed_draft = None;
                // 每条新的 assistant 消息重置流式标记，防止同轮多步工具调用后吞掉非流式正文。
                let id = event.get("message").and_then(message_id);
                self.output.begin(id);
                let mut step = ActiveStream::new(now, id);
                if let Some(message) = event.get("message") {
                    if str_field(message, "model") == Some("<synthetic>") {
                        step.synthetic = true;
                    } else {
                        if let Some(model) = extract_model(message) {
                            self.model = Some(model.to_owned());
                            step.model = Some(model.to_owned());
                        }
                        if let Some(usage) = message.get("usage") {
                            step.observe_usage(usage, false);
                        }
                    }
                }
                self.active_stream = Some(step);
                out.extend(self.emit_stream_context());
                out
            }
            "message_delta" => {
                if let Some(step) = self.active_stream.as_mut()
                    && !step.synthetic
                {
                    if event
                        .pointer("/delta/stop_reason")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        step.has_stop_reason = true;
                    }
                    if let Some(usage) = event.get("usage") {
                        step.observe_usage(usage, true);
                    }
                }
                Vec::new()
            }
            "message_stop" => {
                if is_abandoned_stop(event) {
                    return self.abort_active_or_unconfirmed();
                }
                let result = self.emit_stream_context();
                if let Some(step) = self.active_stream.take() {
                    if step.has_unconfirmed_draft() {
                        // 尚未见 stop_reason/output_tokens 的异常收尾暂挂待确认，遇后续 api_retry 精准撤回。
                        self.unconfirmed_draft = Some(step);
                    } else {
                        self.unconfirmed_draft = None;
                        if self.inferences.len() < MAX_TURN_INFERENCES
                            && let Some(inference) = step.into_inference(now)
                        {
                            self.inferences.push(inference);
                        }
                    }
                }
                result
            }
            "content_block_delta" => {
                let Some(delta) = event.get("delta") else {
                    return Vec::new();
                };
                match str_field(delta, "type").unwrap_or("") {
                    "text_delta" => str_field(delta, "text")
                        .filter(|s| !s.is_empty())
                        .map(|text| {
                            self.output.record_delta(text);
                            if let Some(step) = self.active_stream.as_mut() {
                                step.push_text(text);
                            }
                            vec![DriverEvent::TextDelta {
                                text: text.to_string(),
                            }]
                        })
                        .unwrap_or_default(),
                    "thinking_delta" => str_field(delta, "thinking")
                        .filter(|s| !s.is_empty())
                        .map(|text| {
                            if let Some(step) = self.active_stream.as_mut() {
                                step.push_thinking(text);
                            }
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
                if str_field(block, "type") != Some("tool_use") {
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
        if str_field(message, "model") == Some("<synthetic>") {
            return Vec::new();
        }
        let msg_id = message_id(message);
        let current = self.output.observe_snapshot(msg_id);
        self.record_model(message);
        let mut out = if let Some(step) = self.active_stream.as_mut() {
            if !step.synthetic {
                if step.model.is_none()
                    && let Some(model) = extract_model(message)
                {
                    step.model = Some(model.to_owned());
                }
                if let Some(usage) = message.get("usage") {
                    step.observe_usage(usage, false);
                }
            }
            Vec::new()
        } else {
            message
                .get("usage")
                .and_then(parse_usage)
                .filter(|usage| usage.input_tokens != 0)
                .and_then(|usage| self.emit_context(usage.total_tokens))
                .into_iter()
                .collect()
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return out;
        };
        if current
            && let Some(step) = self
                .active_stream
                .as_mut()
                .or(self.unconfirmed_draft.as_mut())
        {
            step.confirm(msg_id, content);
        }
        let mut assistant_text = String::new();
        for block in content {
            match str_field(block, "type").unwrap_or("") {
                "text" => {
                    if let Some(text) = str_field(block, "text").filter(|s| !s.is_empty()) {
                        assistant_text.push_str(text);
                    }
                }
                "tool_use" => out.extend(self.emit_tool_started(block)),
                _ => {}
            }
        }
        if current && !assistant_text.is_empty() {
            if let Some(delta) = self.output.diff_snapshot(msg_id, &assistant_text) {
                out.push(DriverEvent::TextDelta { text: delta });
            }
            self.last_committed_text = Some(assistant_text);
        }
        out
    }

    fn record_model(&mut self, message: &Value) {
        if let Some(model) = extract_model(message) {
            self.model = Some(model.to_owned());
        }
    }

    fn emit_stream_context(&mut self) -> Vec<DriverEvent> {
        self.active_stream
            .as_ref()
            .filter(|step| !step.synthetic && step.input_tokens() != 0)
            .map(ActiveStream::total_tokens)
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

    fn on_user(&mut self, msg: &Value) -> Vec<DriverEvent> {
        let Some(content) = msg
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in content {
            if str_field(block, "type") != Some("tool_result") {
                continue;
            }
            self.unconfirmed_draft = None;
            if let Some(step) = self.active_stream.as_mut() {
                step.confirm_tool_boundary();
            }
            self.output.begin(None);
            let call_id = str_field(block, "tool_use_id")
                .unwrap_or("tool")
                .to_string();
            let ok = block.get("is_error").and_then(Value::as_bool) != Some(true);
            let fallback_diff = self.pending_edit_diffs.remove(&call_id);
            let plain = extract_tool_result_text(block.get("content")).unwrap_or_default();
            let preferred = if ok && !crate::diff_util::looks_like_unified_diff(&plain) {
                crate::diff_util::extract_claude_tool_result_diff(msg).or(fallback_diff)
            } else {
                None
            };
            let output = truncate_chars(
                preferred.as_deref().unwrap_or(&plain),
                TOOL_PAYLOAD_GUARD_CHARS,
            );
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
        if let Some(id) = ["uuid", "request_id"]
            .into_iter()
            .filter_map(|key| msg.get(key).and_then(Value::as_str))
            .find(|id| !id.is_empty())
            && !self.consumed_results.insert(id.to_owned())
        {
            return (Vec::new(), None);
        }
        let mut out = self.emit_stream_context();
        self.active_stream = None;
        self.unconfirmed_draft = None;
        let inferences = std::mem::take(&mut self.inferences);
        let mut usage = msg.get("usage").and_then(parse_usage);
        if let Some(ref mut turn_usage) = usage
            && !inferences.is_empty()
        {
            turn_usage.inferences = Some(inferences);
        }
        if let Some(limit) = parse_context_window(msg, self.model.as_deref()) {
            out.push(match self.last_context_used {
                Some(used) => DriverEvent::ContextUpdated {
                    used,
                    limit: Some(limit),
                },
                None => DriverEvent::ContextWindow { limit },
            });
        }
        let cls = classify_result(msg);
        let is_err = cls.is_error;
        let interrupted = cls.interrupted;
        let text = cls.message.clone();
        self.last_result_meta = cls;
        if !is_err
            && !interrupted
            && !self.output.emitted
            && let Some(ref body) = text
            && self.last_committed_text.as_deref().map(str::trim) != Some(body.as_str())
        {
            self.output.record_delta(body);
            out.push(DriverEvent::TextDelta { text: body.clone() });
        }
        let finish = if interrupted {
            (false, None, usage)
        } else if is_err {
            (false, text, usage)
        } else {
            (true, None, usage)
        };
        (out, Some(finish))
    }

    fn emit_tool_started(&mut self, block: &Value) -> Vec<DriverEvent> {
        let call_id = str_field(block, "id").unwrap_or("tool").to_string();
        if !self.started_tools.insert(call_id.clone()) {
            return Vec::new();
        }
        let name = str_field(block, "name").unwrap_or("tool").to_string();
        if self.pending_edit_diffs.len() < 64
            && let Some(input) = block.get("input")
            && let Some(diff) = crate::diff_util::extract_claude_edit_input_diff(&name, input)
        {
            self.pending_edit_diffs.insert(call_id.clone(), diff);
        }
        let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
        vec![DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        }]
    }
}

const CLAUDE_INPUT_KEYS: &[&str] = &[
    "command",
    "file_path",
    "path",
    "pattern",
    "query",
    "description",
];

pub(crate) fn summarize_input(input: &Value) -> String {
    let brief = crate::session_kit::brief_json_value(input, CLAUDE_INPUT_KEYS);
    if brief.is_empty() {
        brief
    } else {
        truncate_chars(&brief, TOOL_PAYLOAD_GUARD_CHARS)
    }
}

fn extract_tool_result_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => (!text.trim().is_empty()).then(|| text.trim().to_string()),
        Value::Array(items) => join_content_text(items.iter().filter_map(text_part)),
        _ => None,
    }
}

fn extract_model(message: &Value) -> Option<&str> {
    str_field(message, "model").filter(|m| !m.is_empty() && *m != "<synthetic>")
}

fn parse_usage(usage: &Value) -> Option<TurnUsage> {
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
    (total > 0).then_some(TurnUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        inferences: None,
    })
}

fn strip_model_bracket_suffix(id: &str) -> &str {
    match id.rsplit_once('[') {
        Some((base, rest)) if rest.ends_with(']') && !base.is_empty() => base,
        _ => id,
    }
}

fn parse_context_window(msg: &Value, model: Option<&str>) -> Option<u64> {
    let models = msg.get("modelUsage")?.as_object()?;
    let usage = model
        .and_then(|id| {
            models.get(id).or_else(|| {
                let target = strip_model_bracket_suffix(id);
                models
                    .iter()
                    .find(|(k, _)| strip_model_bracket_suffix(k).eq_ignore_ascii_case(target))
                    .map(|(_, v)| v)
            })
        })
        .or_else(|| {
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

#[cfg(test)]
#[path = "retry_tests.rs"]
mod retry_tests;
