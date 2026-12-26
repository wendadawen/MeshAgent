//! Claude Code 双向 `stream-json` 事件映射（原文落库、零 I/O，可独立单测）。

use std::collections::HashSet;
use std::time::Instant;

use mesh_protocol::{MAX_TURN_INFERENCES, StreamChannel, TurnInference, TurnUsage};
use serde_json::Value;

use crate::claude::result_class::{ResultClassification, classify_result};
use crate::claude::stream::{
    ActiveStream, CompactTracker, ContextTracker, is_abandoned_stop, message_id,
};
use crate::claude::text_output::TextOutput;
pub(crate) use crate::claude::usage::summarize_input;
use crate::claude::usage::{ClaudeToolTracker, extract_model, parse_context_window, parse_usage};
use crate::json_util::str_field;
use crate::traits::DriverEvent;

/// 单轮结束摘要：`(ok, error, usage)`。
pub(crate) type TurnOutcome = (bool, Option<String>, Option<TurnUsage>);

/// 单个流式 `input_json_delta` 缓冲上限（128 KiB），防异常流撑爆内存。
const MAX_PENDING_TOOL_JSON_BYTES: usize = 128 * 1024;

struct PendingToolBlock {
    block: Value,
    partial_json: String,
    overflowed: bool,
}

#[derive(Default)]
pub(crate) struct ClaudeTurnParser {
    last_session_id: Option<String>,
    output: TextOutput,
    tools: ClaudeToolTracker,
    consumed_results: HashSet<String>,
    /// 流式 `content_block_start` 的空入参 `tool_use` 块，等待 `input_json_delta` 拼完后发射。
    pending_tool_blocks: std::collections::HashMap<usize, PendingToolBlock>,
    /// 流式异常收口（无 `message_delta` 且未确认）的在途草稿，遇 `api_retry` 或下一次 `message_start` 时回滚。
    unconfirmed_draft: Option<ActiveStream>,
    active_block_index: Option<usize>,
    context: ContextTracker,
    active_stream: Option<ActiveStream>,
    inferences: Vec<TurnInference>,
    model: Option<String>,
    compact: CompactTracker,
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

    pub(super) fn clear_consumed_results(&mut self) {
        self.consumed_results.clear();
    }

    pub(super) fn take_result_meta(&mut self) -> ResultClassification {
        std::mem::take(&mut self.last_result_meta)
    }

    #[cfg(test)]
    pub(crate) fn is_compacting(&self) -> bool {
        self.compact.is_compacting()
    }

    pub(crate) fn reset_turn(&mut self) {
        self.output = TextOutput::default();
        self.tools.clear();
        // 每轮开始与进程重启后必须清空去重集合，避免后续轮次复用 result.uuid/request_id 吞掉 TurnFinished（V50-628）。
        self.consumed_results.clear();
        self.pending_tool_blocks.clear();
        self.unconfirmed_draft = None;
        self.active_block_index = None;
        self.context.reset();
        self.active_stream = None;
        self.inferences.clear();
        self.model = None;
        self.compact.reset_turn();
        self.last_result_meta = ResultClassification::default();
    }

    fn seal_pending_drafts(&mut self) {
        self.unconfirmed_draft = None;
        if let Some(step) = self.active_stream.as_mut() {
            step.confirm_tool_boundary();
        }
        self.output.confirm_all_current();
    }

    fn abort_active_or_unconfirmed(&mut self) -> Vec<DriverEvent> {
        self.active_block_index = None;
        self.pending_tool_blocks.clear();
        let target = match self.active_stream.take() {
            Some(step) if !step.synthetic => Some(step),
            _ => self.unconfirmed_draft.take(),
        };
        target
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
                self.compact.on_status(str_field(msg, "status"));
                return Vec::new();
            }
            "compact_boundary" => {
                self.context.reset();
                self.active_stream = None;
                self.unconfirmed_draft = None;
                self.active_block_index = None;
                self.pending_tool_blocks.clear();
                // 压缩边界重置步态，防止吞掉压缩后 result 兜底正文。
                self.output.confirm_all_current();
                self.output.begin(None);
                let uuid = str_field(msg, "uuid").filter(|s| !s.is_empty());
                return if self.compact.on_boundary(uuid) {
                    vec![DriverEvent::ContextCompacted]
                } else {
                    Vec::new()
                };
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
            "message_start" => self.on_message_start(event, now),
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
                if self.active_stream.as_ref().is_some_and(|s| s.synthetic) {
                    self.active_stream = None;
                    return Vec::new();
                }
                if is_abandoned_stop(event) {
                    return self.abort_active_or_unconfirmed();
                }
                let mut result = self.flush_all_pending_tool_blocks();
                result.extend(self.emit_stream_context());
                if let Some(step) = self.active_stream.take() {
                    if step.has_unconfirmed_draft(&self.output) {
                        self.unconfirmed_draft = Some(step);
                    } else {
                        self.unconfirmed_draft = None;
                        self.output.confirm_all_current();
                        if self.inferences.len() < MAX_TURN_INFERENCES
                            && let Some(inference) = step.into_inference(now)
                        {
                            self.inferences.push(inference);
                        }
                    }
                }
                result
            }
            "content_block_delta" => self.on_content_block_delta(event),
            "content_block_start" => {
                if self.active_stream.as_ref().is_some_and(|s| s.synthetic) {
                    return Vec::new();
                }
                let block_idx = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                if let Some(idx) = block_idx {
                    self.active_block_index = Some(idx);
                }
                let Some(block) = event.get("content_block") else {
                    return Vec::new();
                };
                if str_field(block, "type") != Some("tool_use") {
                    return Vec::new();
                }
                let has_input = !block
                    .get("input")
                    .map(summarize_input)
                    .unwrap_or_default()
                    .is_empty();
                if has_input {
                    return self.emit_tool_started(block);
                }
                let key = block_idx.or(self.active_block_index).unwrap_or(0);
                self.pending_tool_blocks.insert(
                    key,
                    PendingToolBlock {
                        block: block.clone(),
                        partial_json: String::new(),
                        overflowed: false,
                    },
                );
                Vec::new()
            }
            "content_block_stop" => {
                let stop_idx = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .or(self.active_block_index);
                self.active_block_index = None;
                stop_idx
                    .map(|idx| self.flush_pending_tool_block(idx))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    fn on_message_start(&mut self, event: &Value, now: Instant) -> Vec<DriverEvent> {
        let message = event.get("message");
        self.active_block_index = None;
        if message.is_some_and(|m| str_field(m, "model") == Some("<synthetic>")) {
            // `<synthetic>` 严禁重置 `output.begin` 或破坏真实未确认草稿。
            if let Some(prev) = self.active_stream.take()
                && !prev.synthetic
                && prev.has_unconfirmed_draft(&self.output)
            {
                self.unconfirmed_draft = Some(prev);
            }
            self.active_stream = Some(ActiveStream::new_synthetic(now));
            return Vec::new();
        }
        let prev_unconfirmed = match self.active_stream.take() {
            Some(prev) if prev.synthetic => self.unconfirmed_draft.take(),
            Some(prev) => {
                self.unconfirmed_draft = None;
                (!prev.has_stop_reason).then_some(prev)
            }
            None => self.unconfirmed_draft.take(),
        };
        let mut out = prev_unconfirmed
            .map(|prev| self.output.rollback(&prev))
            .unwrap_or_default();
        let id = message.and_then(message_id);
        self.output.begin(id);
        let mut step = ActiveStream::new(now, id);
        if let Some(message) = message {
            if let Some(model) = extract_model(message) {
                self.model = Some(model.to_owned());
                step.model = Some(model.to_owned());
            }
            if let Some(usage) = message.get("usage") {
                step.observe_usage(usage, false);
            }
        }
        self.active_stream = Some(step);
        out.extend(self.emit_stream_context());
        out
    }

    fn on_content_block_delta(&mut self, event: &Value) -> Vec<DriverEvent> {
        if self.active_stream.as_ref().is_some_and(|s| s.synthetic) {
            return Vec::new();
        }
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
            "input_json_delta" => {
                if let Some(part) = str_field(delta, "partial_json").filter(|s| !s.is_empty())
                    && let Some(pending) = self.pending_tool_blocks.get_mut(&block_idx)
                    && !pending.overflowed
                {
                    if pending.partial_json.len().saturating_add(part.len())
                        <= MAX_PENDING_TOOL_JSON_BYTES
                    {
                        pending.partial_json.push_str(part);
                    } else {
                        pending.overflowed = true;
                        pending.partial_json.clear();
                    }
                }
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
            Vec::new()
        } else {
            if let Some(model) = extract_model(message) {
                self.model = Some(model.to_owned());
            }
            if let Some(step) = self.active_stream.as_mut() {
                step.observe_assistant_snapshot(msg_id, message);
                Vec::new()
            } else {
                message
                    .get("usage")
                    .and_then(parse_usage)
                    .filter(|usage| usage.input_tokens != 0)
                    .and_then(|usage| self.context.observe(msg_id, usage.total_tokens))
                    .into_iter()
                    .collect()
            }
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return out;
        };
        if current {
            let diff = self.output.diff_content_blocks(msg_id, content);
            let sealed_text_chars = self
                .active_stream
                .as_mut()
                .filter(|s| !s.synthetic)
                .or(self.unconfirmed_draft.as_mut())
                .map_or(0, |step| {
                    step.confirm(msg_id, content, diff.newly_confirmed_chars)
                });
            if sealed_text_chars > 0 {
                self.output
                    .advance_confirmed_chars(msg_id, sealed_text_chars);
            }
            if self
                .unconfirmed_draft
                .as_ref()
                .is_some_and(|step| !step.has_unconfirmed_draft(&self.output))
            {
                self.unconfirmed_draft = None;
            }
            if let Some(text) = diff.delta {
                if diff.rollback_chars > 0 {
                    out.push(DriverEvent::StreamRollback {
                        channel: StreamChannel::Text,
                        chars: diff.rollback_chars,
                    });
                }
                self.seal_pending_drafts();
                out.push(DriverEvent::TextDelta { text });
            }
        }
        for block in content {
            if str_field(block, "type") == Some("tool_use") {
                if let Some(id) = block.get("id").filter(|v| !v.is_null()) {
                    self.pending_tool_blocks
                        .retain(|_, p| p.block.get("id") != Some(id));
                }
                out.extend(self.emit_tool_started(block));
            }
        }
        out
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
        self.context
            .observe(id.as_deref(), used)
            .into_iter()
            .collect()
    }

    fn on_user(&mut self, msg: &Value) -> Vec<DriverEvent> {
        let mut flushed = self.flush_all_pending_tool_blocks();
        let output = &mut self.output;
        let active = &mut self.active_stream;
        let unconfirmed = &mut self.unconfirmed_draft;
        let stream_stopped = active.is_none();
        flushed.extend(self.tools.collect_user_results(msg, stream_stopped, || {
            *unconfirmed = None;
            if let Some(step) = active.as_mut() {
                step.confirm_tool_boundary();
            }
            output.confirm_all_current();
            output.begin(None);
        }));
        flushed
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
            out.push(match self.context.last_used() {
                Some(used) => DriverEvent::ContextUpdated {
                    used,
                    limit: Some(limit),
                },
                None => DriverEvent::ContextWindow { limit },
            });
        }
        let cls = classify_result(msg);
        let (is_err, interrupted, text) = (cls.is_error, cls.interrupted, cls.message.clone());
        self.last_result_meta = cls;
        if !is_err
            && !interrupted
            && let Some(ref body) = text
            && self.output.should_emit_result_fallback(body)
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

    fn flush_pending_tool_block(&mut self, idx: usize) -> Vec<DriverEvent> {
        let Some(mut pending) = self.pending_tool_blocks.remove(&idx) else {
            return Vec::new();
        };
        if !pending.overflowed
            && !pending.partial_json.trim().is_empty()
            && let Ok(parsed) = serde_json::from_str::<Value>(&pending.partial_json)
            && let Some(obj) = pending.block.as_object_mut()
        {
            obj.insert("input".to_owned(), parsed);
        }
        self.emit_tool_started(&pending.block)
    }

    fn flush_all_pending_tool_blocks(&mut self) -> Vec<DriverEvent> {
        if self.pending_tool_blocks.is_empty() {
            return Vec::new();
        }
        let mut keys: Vec<usize> = self.pending_tool_blocks.keys().copied().collect();
        keys.sort_unstable();
        let mut out = Vec::new();
        for key in keys {
            out.extend(self.flush_pending_tool_block(key));
        }
        out
    }

    fn emit_tool_started(&mut self, block: &Value) -> Vec<DriverEvent> {
        let Some(event) = self.tools.record_started(block) else {
            return Vec::new();
        };
        // 工具卡片一旦发射即落到前端时间线尾部，必须先封口前置草稿，禁止后续跨工具回滚。
        self.seal_pending_drafts();
        vec![event]
    }
}

#[cfg(test)]
#[path = "map_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "retry_tests.rs"]
mod retry_tests;
