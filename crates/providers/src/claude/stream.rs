//! Claude Code 单次流式模型响应状态：按 `(message_id, block_index)` 追踪在途正文/思考草稿、用量与逐次推理观测。

use std::collections::{HashMap, HashSet};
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

#[derive(Clone, Default)]
struct TextBlock {
    block_index: Option<usize>,
    text: String,
    confirmed: usize,
    from_stream: bool,
}

impl TextBlock {
    fn pending_chars(&self) -> usize {
        self.text[self.confirmed..].chars().count()
    }
}

/// 按 `(message_id, block_index)` 追踪已发射文本块：既防止流式/重复快照重放，又避免同 `message.id` 多文本块丢字或重复。
#[derive(Default)]
pub(super) struct TextOutput {
    current: Option<String>,
    seen_ids: HashSet<String>,
    messages: HashMap<String, Vec<TextBlock>>,
    unnamed_blocks: Vec<TextBlock>,
    pub(super) emitted: bool,
}

impl TextOutput {
    pub(super) fn begin(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.seen_ids.insert(id.to_owned());
        }
        self.current = id.map(str::to_owned);
        self.unnamed_blocks.clear();
        self.emitted = false;
    }

    /// 有些流缺少 `message_start.id`，允许后续块补全；已出现过的旧消息（即使曾被回滚清空）不能重新占用当前步骤。
    pub(super) fn observe_snapshot(&mut self, id: Option<&str>) -> bool {
        let Some(id) = id else {
            return true;
        };
        if self.current.as_deref() != Some(id) && self.seen_ids.contains(id) {
            return false;
        }
        self.seen_ids.insert(id.to_owned());
        if self.current.is_none() {
            self.current = Some(id.to_owned());
            if !self.unnamed_blocks.is_empty() {
                let migrated = std::mem::take(&mut self.unnamed_blocks);
                self.messages
                    .entry(id.to_owned())
                    .or_default()
                    .extend(migrated);
            }
        }
        true
    }

    fn blocks_mut(&mut self, id: Option<&str>) -> &mut Vec<TextBlock> {
        if let Some(id) = id {
            self.seen_ids.insert(id.to_owned());
            self.current = Some(id.to_owned());
            self.messages.entry(id.to_owned()).or_default()
        } else if let Some(ref cur) = self.current {
            self.messages.entry(cur.clone()).or_default()
        } else {
            &mut self.unnamed_blocks
        }
    }

    /// 按 `(message_id, block_index)` 记录流式增量文本。
    pub(super) fn record_delta(&mut self, block_index: usize, delta: &str) {
        let blocks = if let Some(ref cur) = self.current {
            self.messages.entry(cur.clone()).or_default()
        } else {
            &mut self.unnamed_blocks
        };
        if let Some(existing) = blocks
            .iter_mut()
            .find(|b| b.from_stream && b.block_index == Some(block_index))
        {
            existing.text.push_str(delta);
        } else {
            blocks.push(TextBlock {
                block_index: Some(block_index),
                text: delta.to_owned(),
                confirmed: 0,
                from_stream: true,
            });
        }
        self.emitted = true;
    }

    /// 对齐 `assistant` 消息中的文本块集合（兼容累积数组与单块分帧上报），返回 `(新增增量, 该消息完整已提交文本)`。
    pub(super) fn diff_content_blocks(
        &mut self,
        id: Option<&str>,
        content: &[Value],
    ) -> (Option<String>, Option<String>) {
        let incoming: Vec<(usize, Option<usize>, &str)> = content
            .iter()
            .enumerate()
            .filter(|(_, b)| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|(pos, b)| {
                let text = b
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let explicit = b.get("index").and_then(Value::as_u64).map(|i| i as usize);
                Some((pos, explicit, text))
            })
            .collect();
        if incoming.is_empty() {
            return (None, None);
        }
        let is_single_frame = content.len() == 1 && incoming.len() == 1;
        let blocks = self.blocks_mut(id);
        let mut delta_out = String::new();

        for (pos, explicit_idx, snap) in incoming {
            let target_idx = explicit_idx.unwrap_or(pos);
            let matched_pos = if let Some(idx) = explicit_idx {
                blocks.iter().position(|b| b.block_index == Some(idx))
            } else if !is_single_frame {
                blocks.iter().position(|b| b.block_index == Some(pos))
            } else {
                find_single_frame_target(blocks, snap)
            };

            if let Some(b_pos) = matched_pos {
                let blk = &mut blocks[b_pos];
                if snap == blk.text || blk.text.starts_with(snap) {
                    blk.confirmed = blk.confirmed.max(snap.len());
                } else if let Some(tail) = snap.strip_prefix(&blk.text) {
                    delta_out.push_str(tail);
                    blk.text.push_str(tail);
                    blk.confirmed = blk.text.len();
                } else if !blk.from_stream && is_single_frame {
                    // 单块逐帧上报的新独立文本块（即使与前一块有公共前后缀也不丢字）。
                    blocks.push(TextBlock {
                        block_index: None,
                        text: snap.to_owned(),
                        confirmed: snap.len(),
                        from_stream: false,
                    });
                    delta_out.push_str(snap);
                } else {
                    delta_out.push_str(snap);
                    blk.text = snap.to_owned();
                    blk.confirmed = blk.text.len();
                }
            } else {
                blocks.push(TextBlock {
                    block_index: if is_single_frame && explicit_idx.is_none() {
                        None
                    } else {
                        Some(target_idx)
                    },
                    text: snap.to_owned(),
                    confirmed: snap.len(),
                    from_stream: false,
                });
                delta_out.push_str(snap);
            }
        }

        let full_committed: String = blocks.iter().map(|b| b.text.as_str()).collect();
        self.emitted = true;
        (
            (!delta_out.is_empty()).then_some(delta_out),
            (!full_committed.is_empty()).then_some(full_committed),
        )
    }

    pub(super) fn confirm_all_current(&mut self) {
        let blocks = if let Some(ref cur) = self.current {
            self.messages.get_mut(cur)
        } else {
            Some(&mut self.unnamed_blocks)
        };
        if let Some(blocks) = blocks {
            for b in blocks {
                b.confirmed = b.text.len();
            }
        }
    }

    pub(super) fn pending_text_chars(&self, step_id: Option<&str>) -> usize {
        let target_id = step_id.or(self.current.as_deref());
        match target_id {
            Some(id) => self
                .messages
                .get(id)
                .map(|bs| bs.iter().map(TextBlock::pending_chars).sum())
                .unwrap_or(0),
            None => self
                .unnamed_blocks
                .iter()
                .map(TextBlock::pending_chars)
                .sum(),
        }
    }

    pub(super) fn rollback(&mut self, step: &ActiveStream) -> Vec<DriverEvent> {
        if self.current.is_some() && step.id.is_some() && self.current != step.id {
            return Vec::new();
        }
        let text_chars = self
            .pending_text_chars(step.id.as_deref())
            .max(step.text.pending_chars());
        let target_id = step.id.clone().or_else(|| self.current.clone());
        if let Some(id) = target_id {
            if let Some(blocks) = self.messages.get_mut(&id) {
                for b in blocks.iter_mut() {
                    b.text.truncate(b.confirmed);
                }
                blocks.retain(|b| !b.text.is_empty());
                if blocks.is_empty() {
                    self.messages.remove(&id);
                    if self.current.as_deref() == Some(id.as_str()) {
                        self.emitted = false;
                    }
                }
            }
        } else {
            for b in &mut self.unnamed_blocks {
                b.text.truncate(b.confirmed);
            }
            self.unnamed_blocks.retain(|b| !b.text.is_empty());
            if self.unnamed_blocks.is_empty() {
                self.emitted = false;
            }
        }
        rollback_pair(text_chars, step.thinking.pending_chars())
    }
}

fn find_single_frame_target(blocks: &[TextBlock], snap: &str) -> Option<usize> {
    // 1) 优先匹配尚未完全确认且前缀吻合的流式块；
    if let Some(pos) = blocks.iter().position(|b| {
        b.from_stream
            && b.confirmed < b.text.len()
            && (snap.starts_with(&b.text) || b.text.starts_with(snap))
    }) {
        return Some(pos);
    }
    // 2) 匹配已确认流式块的重复/前缀快照重放；
    if let Some(pos) = blocks.iter().position(|b| {
        b.from_stream && (b.text == snap || (snap.len() <= b.confirmed && b.text.starts_with(snap)))
    }) {
        return Some(pos);
    }
    // 3) 非流式逐块帧：仅当与最后一块完全相等（重复快照）时去重，避免新块因是旧块子串被误吞。
    blocks
        .len()
        .checked_sub(1)
        .filter(|&last| !blocks[last].from_stream && blocks[last].text == snap)
}

/// 跟踪单通道草稿已确认水位（思考通道与 `ActiveStream` 未确认判定共用）。
#[derive(Default)]
struct Draft {
    body: String,
    confirmed: usize,
}

impl Draft {
    fn confirm(&mut self, snapshot: &str) {
        if snapshot.is_empty() {
            return;
        }
        if self.body.starts_with(snapshot) {
            self.confirmed = self.confirmed.max(snapshot.len());
        } else if self.body[self.confirmed..].starts_with(snapshot) {
            self.confirmed += snapshot.len();
        } else if snapshot.starts_with(&self.body) {
            self.confirmed = self.body.len();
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
    pub(super) id: Option<String>,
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

    pub(super) fn has_unconfirmed_draft(&self, output: &TextOutput) -> bool {
        !self.has_stop_reason
            && !self.has_final_output
            && (output.pending_text_chars(self.id.as_deref()) > 0
                || self.text.confirmed < self.text.body.len()
                || self.thinking.confirmed < self.thinking.body.len())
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
