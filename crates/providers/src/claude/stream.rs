//! Claude Code 单次流式模型响应状态：追踪在途正文/思考草稿、用量与逐次推理观测。

use std::time::Instant;

use mesh_protocol::{StreamChannel, TurnInference};
use serde_json::Value;

use crate::traits::DriverEvent;

/// 单次正在进行的流式模型响应状态（仅配对正常 `message_start` → `message_stop` 时落成一条观测步）。
pub(super) struct ActiveStream {
    started_at: Instant,
    pub(super) model: Option<String>,
    pub(super) synthetic: bool,
    has_input: bool,
    pub(super) has_final_output: bool,
    pub(super) has_stop_reason: bool,
    pub(super) committed: bool,
    raw_input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    pub(super) text_chars: usize,
    pub(super) thinking_chars: usize,
}

impl ActiveStream {
    pub(super) fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            model: None,
            synthetic: false,
            has_input: false,
            has_final_output: false,
            has_stop_reason: false,
            committed: false,
            raw_input_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            output_tokens: 0,
            text_chars: 0,
            thinking_chars: 0,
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

    pub(super) fn has_unconfirmed_draft(&self) -> bool {
        !self.committed
            && !self.has_stop_reason
            && !self.has_final_output
            && (self.text_chars > 0 || self.thinking_chars > 0)
    }

    /// 构造未落定草稿的精确回滚事件（先正文后思考，保证与时间线追加顺序严格互逆）。
    pub(super) fn rollback_events(&self) -> Vec<DriverEvent> {
        if self.committed {
            return Vec::new();
        }
        rollback_pair(self.text_chars, self.thinking_chars)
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

pub(super) fn rollback_pair(text_chars: usize, thinking_chars: usize) -> Vec<DriverEvent> {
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
