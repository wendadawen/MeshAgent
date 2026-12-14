//! Claude Code 单次流式模型响应状态：追踪在途正文/思考草稿、用量与逐次推理观测。

use std::collections::HashSet;
use std::time::Instant;

use mesh_protocol::{StreamChannel, TurnInference};
use serde_json::Value;

use crate::traits::DriverEvent;

pub(super) fn message_id(message: &Value) -> Option<&str> {
    message
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// 只对同一条消息去重；缺少原生编号时退回到当前工具步骤的输出状态。
#[derive(Default)]
pub(super) struct TextOutput {
    current: Option<String>,
    ids: HashSet<String>,
    pub(super) emitted: bool,
}

impl TextOutput {
    pub(super) fn begin(&mut self, id: Option<&str>) {
        self.current = id.map(str::to_owned);
        self.emitted = false;
    }

    /// 有些流缺少 message_start.id，允许后续块补全；旧消息副本不能重新占用当前步骤。
    pub(super) fn observe_snapshot(&mut self, id: Option<&str>) -> bool {
        let Some(id) = id else {
            return true;
        };
        if self.current.as_deref() != Some(id) && self.ids.contains(id) {
            return false;
        }
        if self.current.is_none() {
            self.current = Some(id.to_owned());
            if self.emitted {
                self.ids.insert(id.to_owned());
            }
        }
        true
    }

    pub(super) fn record(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.current = Some(id.to_owned());
        }
        if !self.emitted || id.is_some() {
            self.ids.extend(self.current.clone());
        }
        self.emitted = true;
    }

    pub(super) fn already_emitted(&self, id: Option<&str>) -> bool {
        id.map_or(self.emitted, |id| self.ids.contains(id))
    }

    pub(super) fn rollback(&mut self, step: &ActiveStream) -> Vec<DriverEvent> {
        if self.current.is_some() && step.id.is_some() && self.current != step.id {
            return Vec::new();
        }
        if step.text.confirmed == 0 && !step.text.body.is_empty() {
            if let Some(id) = &self.current {
                self.ids.remove(id);
            }
            self.emitted = false;
        }
        step.rollback_events()
    }
}

/// 快照既可能是完整前缀，也可能仅包含刚完成的单个块。只推进实际匹配的水位。
#[derive(Default)]
struct Draft {
    body: String,
    confirmed: usize,
}

impl Draft {
    fn confirm(&mut self, snapshot: &str) {
        if self.body.starts_with(snapshot) {
            self.confirmed = self.confirmed.max(snapshot.len());
        } else if self.body[self.confirmed..].starts_with(snapshot) {
            self.confirmed += snapshot.len();
        }
    }

    fn pending_chars(&self) -> usize {
        self.body[self.confirmed..].chars().count()
    }
}

/// 单次正在进行的流式模型响应状态（仅配对正常 `message_start` → `message_stop` 时落成一条观测步）。
pub(super) struct ActiveStream {
    started_at: Instant,
    pub(super) model: Option<String>,
    pub(super) synthetic: bool,
    has_input: bool,
    pub(super) has_final_output: bool,
    pub(super) has_stop_reason: bool,
    id: Option<String>,
    raw_input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    text: Draft,
    thinking: Draft,
}

impl ActiveStream {
    pub(super) fn new(started_at: Instant, id: Option<&str>) -> Self {
        Self {
            started_at,
            model: None,
            synthetic: false,
            has_input: false,
            has_final_output: false,
            has_stop_reason: false,
            id: id.map(str::to_owned),
            raw_input_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            output_tokens: 0,
            text: Draft::default(),
            thinking: Draft::default(),
        }
    }

    pub(super) fn observe_usage(&mut self, raw: &Value, is_message_delta: bool) {
        // 流式后续帧可分别补报各字段，计数在单次请求内只前进不累加。
        if let Some(n) = raw.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_tokens = self.cache_read_tokens.max(n);
        }
        if let Some(n) = raw
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.cache_creation_tokens = self.cache_creation_tokens.max(n);
        }
        if let Some(n) = raw.get("input_tokens").and_then(Value::as_u64) {
            self.has_input = true;
            self.raw_input_tokens = self.raw_input_tokens.max(n);
        }
        if let Some(n) = raw.get("output_tokens").and_then(Value::as_u64) {
            if is_message_delta {
                self.has_final_output = true;
            }
            self.output_tokens = self.output_tokens.max(n);
        }
    }

    pub(super) fn input_tokens(&self) -> u64 {
        self.raw_input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens)
    }

    pub(super) fn total_tokens(&self) -> u64 {
        self.input_tokens().saturating_add(self.output_tokens)
    }

    pub(super) fn push_text(&mut self, text: &str) {
        self.text.body.push_str(text);
    }

    pub(super) fn push_thinking(&mut self, text: &str) {
        self.thinking.body.push_str(text);
    }

    pub(super) fn confirm(&mut self, id: Option<&str>, content: &[Value]) {
        if matches!((self.id.as_deref(), id), (Some(a), Some(b)) if a != b) {
            return;
        }
        if self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        for (kind, draft) in [("text", &mut self.text), ("thinking", &mut self.thinking)] {
            let snapshot: String = content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some(kind))
                .filter_map(|block| block.get(kind).and_then(Value::as_str))
                .collect();
            draft.confirm(&snapshot);
        }
    }

    pub(super) fn confirm_tool_boundary(&mut self) {
        self.text.confirmed = self.text.body.len();
        self.thinking.confirmed = self.thinking.body.len();
    }

    pub(super) fn has_unconfirmed_draft(&self) -> bool {
        !self.has_stop_reason
            && !self.has_final_output
            && (self.text.confirmed < self.text.body.len()
                || self.thinking.confirmed < self.thinking.body.len())
    }

    fn rollback_events(&self) -> Vec<DriverEvent> {
        rollback_pair(self.text.pending_chars(), self.thinking.pending_chars())
    }

    pub(super) fn into_inference(self, stopped_at: Instant) -> Option<TurnInference> {
        if self.synthetic || !self.has_input || !self.has_final_output {
            return None;
        }
        let input_tokens = self.input_tokens();
        if input_tokens == 0 {
            return None;
        }
        let stream_ms = stopped_at
            .checked_duration_since(self.started_at)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .filter(|&ms| ms > 0);
        Some(TurnInference {
            model: self.model,
            input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            stream_ms,
        })
    }
}

fn rollback_pair(text_chars: usize, thinking_chars: usize) -> Vec<DriverEvent> {
    let mut out = Vec::new();
    if text_chars > 0 {
        out.push(DriverEvent::StreamRollback {
            channel: StreamChannel::Text,
            chars: text_chars,
        });
    }
    if thinking_chars > 0 {
        out.push(DriverEvent::StreamRollback {
            channel: StreamChannel::Thinking,
            chars: thinking_chars,
        });
    }
    out
}

/// 识别 Claude Code 断流后合成收尾 `message_stop` 携带的 `abandoned_blocks` 标记。
pub(super) fn is_abandoned_stop(event: &Value) -> bool {
    match event.get("abandoned_blocks") {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(arr)) => !arr.is_empty(),
        _ => false,
    }
}
