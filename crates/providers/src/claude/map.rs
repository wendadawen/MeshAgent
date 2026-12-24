//! Claude Code 双向 `stream-json` 事件映射（原文落库、零 I/O，可独立单测）。

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mesh_protocol::{MAX_TURN_INFERENCES, TurnInference, TurnUsage};
use serde_json::Value;

use crate::claude::result_class::{ResultClassification, classify_result};
use crate::claude::stream::{ActiveStream, TextOutput, is_abandoned_stop, message_id};
pub(crate) use crate::claude::usage::summarize_input;
use crate::claude::usage::{
    PendingEditTool, extract_model, parse_context_window, parse_usage, resolve_tool_result_output,
};
use crate::diff_util::{
    extract_claude_edit_input_diff, extract_claude_edit_target_path, is_claude_edit_tool_name,
};
use crate::json_util::str_field;
use crate::traits::DriverEvent;

/// 单轮结束摘要：`(ok, error, usage)`。
pub(crate) type TurnOutcome = (bool, Option<String>, Option<TurnUsage>);

#[derive(Default)]
pub(crate) struct ClaudeTurnParser {
    last_session_id: Option<String>,
    output: TextOutput,
    consumed_results: HashSet<String>,
    started_tools: HashSet<String>,
    /// 精确绑定到编辑工具 `call_id` 的目标路径与兜底补丁，杜绝非编辑工具或多 `tool_result` 串包。
    pending_edits: HashMap<String, PendingEditTool>,
    /// 流式异常收口（无 `message_delta` 且未确认）的在途草稿，遇 `api_retry` 或下一次 `message_start` 时回滚。
    unconfirmed_draft: Option<ActiveStream>,
    active_block_index: Option<usize>,
    last_committed_text: Option<String>,
    last_context_used: Option<u64>,
    last_context_msg_id: Option<String>,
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
        self.pending_edits.clear();
        self.unconfirmed_draft = None;
        self.active_block_index = None;
        self.last_committed_text = None;
        self.last_context_used = None;
        self.last_context_msg_id = None;
        self.active_stream = None;
        self.inferences.clear();
        self.model = None;
        self.compacting = false;
        self.compaction_emitted = false;
        self.last_result_meta = ResultClassification::default();
    }

    fn abort_active_or_unconfirmed(&mut self) -> Vec<DriverEvent> {
        self.active_block_index = None;
        self.active_stream
            .take()
            .or_else(|| self.unconfirmed_draft.take())
            .map(|step| self.output.rollback(&step))
            .unwrap_or_default()
    }

    pub(crate) fn push(&mut self, msg: &Value) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        self.push_at(msg, Instant::now())
    }

    fn push_at(&mut self, msg: &Value, now: Instant) -> (Vec<DriverEvent>, Option<TurnOutcome>) {
        if msg
            .get("parent_tool_use_id")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        {
            return (Vec::new(), None);
        }
        match str_field(msg, "type").unwrap_or("") {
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
                self.last_context_msg_id = None;
                self.active_stream = None;
                self.unconfirmed_draft = None;
                self.active_block_index = None;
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
                // 上一条流式响应未闭合或残留 unconfirmed_draft（即使缺少 api_retry）重起时，必须先回滚草稿。
                let prev_unconfirmed = match self.active_stream.take() {
                    Some(prev) => {
                        self.unconfirmed_draft = None;
                        (!prev.has_stop_reason).then_some(prev)
                    }
                    None => self.unconfirmed_draft.take(),
                };
                let mut out = prev_unconfirmed
                    .map(|prev| self.output.rollback(&prev))
                    .unwrap_or_default();
                self.active_block_index = None;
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
                self.active_block_index = None;
                if is_abandoned_stop(event) {
                    return self.abort_active_or_unconfirmed();
                }
                let result = self.emit_stream_context();
                if let Some(step) = self.active_stream.take() {
                    if step.has_unconfirmed_draft(&self.output) {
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
                let block_idx = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .or(self.active_block_index)
                    .unwrap_or(0);
                let Some(delta) = event.get("delta") else {
                    return Vec::new();
                };
                match str_field(delta, "type").unwrap_or("") {
                    "text_delta" => str_field(delta, "text")
                        .filter(|s| !s.is_empty())
                        .map(|text| {
                            self.output.record_delta(block_idx, text);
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
                if let Some(idx) = event.get("index").and_then(Value::as_u64) {
                    self.active_block_index = Some(idx as usize);
                }
                let Some(block) = event.get("content_block") else {
                    return Vec::new();
                };
                if str_field(block, "type") != Some("tool_use") {
                    return Vec::new();
                }
                let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
                if input_summary.is_empty() {
                    return Vec::new();
                }
                self.emit_tool_started(block)
            }
            "content_block_stop" => {
                self.active_block_index = None;
                Vec::new()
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
        let mut out = if !current {
            // 迟到的旧消息快照不得覆盖当前模型，也不得倒退污染当前上下文水位。
            Vec::new()
        } else {
            self.record_model(message);
            if let Some(step) = self.active_stream.as_mut() {
                if !step.synthetic
                    && !matches!((step.id.as_deref(), msg_id), (Some(a), Some(b)) if a != b)
                {
                    if step.id.is_none() {
                        step.id = msg_id.map(str::to_owned);
                    }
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
                    .and_then(|usage| self.emit_context_for(msg_id, usage.total_tokens, true))
                    .into_iter()
                    .collect()
            }
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return out;
        };
        if current {
            let (delta, committed) = self.output.diff_content_blocks(msg_id, content);
            if let Some(step) = self
                .active_stream
                .as_mut()
                .or(self.unconfirmed_draft.as_mut())
            {
                step.confirm(msg_id, content);
            }
            if self
                .unconfirmed_draft
                .as_ref()
                .is_some_and(|step| !step.has_unconfirmed_draft(&self.output))
            {
                self.unconfirmed_draft = None;
            }
            if let Some(text) = delta {
                out.push(DriverEvent::TextDelta { text });
            }
            if let Some(full) = committed {
                self.last_committed_text = Some(full);
            }
        }
        for block in content {
            if str_field(block, "type") == Some("tool_use") {
                out.extend(self.emit_tool_started(block));
            }
        }
        out
    }

    fn record_model(&mut self, message: &Value) {
        if let Some(model) = extract_model(message) {
            self.model = Some(model.to_owned());
        }
    }

    fn emit_stream_context(&mut self) -> Vec<DriverEvent> {
        let Some((id, used)) = self
            .active_stream
            .as_ref()
            .filter(|step| !step.synthetic && step.input_tokens() != 0)
            .map(|step| (step.id.clone(), step.total_tokens()))
        else {
            return Vec::new();
        };
        self.emit_context_for(id.as_deref(), used, true)
            .into_iter()
            .collect()
    }

    fn emit_context_for(
        &mut self,
        msg_id: Option<&str>,
        used: u64,
        monotonic_same_msg: bool,
    ) -> Option<DriverEvent> {
        let same_msg = msg_id.is_some() && self.last_context_msg_id.as_deref() == msg_id;
        if monotonic_same_msg && same_msg && self.last_context_used.is_some_and(|prev| used <= prev)
        {
            return None;
        }
        if self.last_context_used == Some(used) {
            if let Some(id) = msg_id {
                self.last_context_msg_id = Some(id.to_owned());
            }
            return None;
        }
        self.last_context_used = Some(used);
        if let Some(id) = msg_id {
            self.last_context_msg_id = Some(id.to_owned());
        }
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
        let result_blocks: Vec<&Value> = content
            .iter()
            .filter(|b| str_field(b, "type") == Some("tool_result"))
            .collect();
        if result_blocks.is_empty() {
            return Vec::new();
        }
        let shared_top_result = msg.get("toolUseResult");
        let mut top_result_consumed = false;
        let synthetic_untracked = self.started_tools.is_empty() && result_blocks.len() == 1;
        let mut out = Vec::with_capacity(result_blocks.len());

        for block in result_blocks {
            self.unconfirmed_draft = None;
            if let Some(step) = self.active_stream.as_mut() {
                step.confirm_tool_boundary();
            }
            self.output.confirm_all_current();
            self.output.begin(None);
            let call_id = str_field(block, "tool_use_id")
                .unwrap_or("tool")
                .to_string();
            let ok = block.get("is_error").and_then(Value::as_bool) != Some(true);
            let pending_edit = self.pending_edits.remove(&call_id);
            let output = resolve_tool_result_output(
                block,
                &call_id,
                ok,
                pending_edit,
                synthetic_untracked,
                shared_top_result,
                &mut top_result_consumed,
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
        self.active_block_index = None;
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
            self.output.record_delta(0, body);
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
        if is_claude_edit_tool_name(&name)
            && self.pending_edits.len() < 64
            && let Some(input) = block.get("input")
        {
            let target_path = extract_claude_edit_target_path(input);
            let fallback_diff = extract_claude_edit_input_diff(&name, input);
            self.pending_edits.insert(
                call_id.clone(),
                PendingEditTool {
                    target_path,
                    fallback_diff,
                },
            );
        }
        let input_summary = block.get("input").map(summarize_input).unwrap_or_default();
        vec![DriverEvent::ToolStarted {
            call_id,
            name,
            input_summary,
        }]
    }
}

#[cfg(test)]
#[path = "map_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "retry_tests.rs"]
mod retry_tests;
