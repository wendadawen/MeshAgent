//! Claude Code 单次流式模型响应状态：以 LIFO 写入栈追踪在途草稿、用量与逐次推理观测。

use std::time::Instant;

use mesh_protocol::{StreamChannel, TurnInference};
use serde_json::Value;

use crate::claude::text_output::TextOutput;
use crate::claude::usage::extract_model;
use crate::traits::DriverEvent;

/// 单个流式 `input_json_delta` 缓冲上限（128 KiB），防异常流撑爆内存。
const MAX_PENDING_TOOL_JSON_BYTES: usize = 128 * 1024;
/// 单轮未完成工具块上限与总字节预算（对齐 Codex `MAX_TRACKED_ITEMS = 512`）。
pub(super) const MAX_TRACKED_ITEMS: usize = 512;
const MAX_PENDING_TOOL_TOTAL_BYTES: usize = 4 * 1024 * 1024;

struct PendingToolBlock {
    block: Value,
    partial_json: String,
    block_bytes: usize,
    overflowed: bool,
}

#[derive(Default)]
pub(super) struct PendingToolBlocks {
    items: std::collections::HashMap<usize, PendingToolBlock>,
    total_bytes: usize,
}

impl PendingToolBlocks {
    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.total_bytes = 0;
    }

    pub(super) fn insert(&mut self, key: usize, block: &Value) {
        let block_bytes = crate::json_util::estimate_json_bytes(block);
        let prev_bytes = self
            .items
            .get(&key)
            .map_or(0, |p| p.block_bytes.saturating_add(p.partial_json.len()));
        let next_total = self
            .total_bytes
            .saturating_sub(prev_bytes)
            .saturating_add(block_bytes);
        let next_count = if self.items.contains_key(&key) {
            self.items.len()
        } else {
            self.items.len() + 1
        };
        if next_count > MAX_TRACKED_ITEMS || next_total > MAX_PENDING_TOOL_TOTAL_BYTES {
            return;
        }
        self.total_bytes = next_total;
        self.items.insert(
            key,
            PendingToolBlock {
                block: block.clone(),
                partial_json: String::new(),
                block_bytes,
                overflowed: false,
            },
        );
    }

    pub(super) fn push_delta(&mut self, key: usize, part: &str) {
        let Some(pending) = self.items.get_mut(&key).filter(|p| !p.overflowed) else {
            return;
        };
        if pending.partial_json.len().saturating_add(part.len()) <= MAX_PENDING_TOOL_JSON_BYTES
            && self.total_bytes.saturating_add(part.len()) <= MAX_PENDING_TOOL_TOTAL_BYTES
        {
            pending.partial_json.push_str(part);
            self.total_bytes = self.total_bytes.saturating_add(part.len());
        } else {
            self.total_bytes = self.total_bytes.saturating_sub(pending.partial_json.len());
            pending.overflowed = true;
            pending.partial_json.clear();
        }
    }

    pub(super) fn retain_not_id(&mut self, id: &Value) {
        let mut dropped = 0usize;
        self.items.retain(|_, p| {
            if p.block.get("id") == Some(id) {
                dropped = dropped
                    .saturating_add(p.block_bytes)
                    .saturating_add(p.partial_json.len());
                false
            } else {
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(dropped);
    }

    pub(super) fn take_block(&mut self, key: usize) -> Option<Value> {
        let mut pending = self.items.remove(&key)?;
        let used = pending
            .block_bytes
            .saturating_add(pending.partial_json.len());
        self.total_bytes = self.total_bytes.saturating_sub(used);
        if !pending.overflowed
            && !pending.partial_json.trim().is_empty()
            && let Ok(parsed) = serde_json::from_str::<Value>(&pending.partial_json)
            && let Some(obj) = pending.block.as_object_mut()
        {
            obj.insert("input".to_owned(), parsed);
        }
        Some(pending.block)
    }

    pub(super) fn sorted_keys(&self) -> Vec<usize> {
        let mut keys: Vec<usize> = self.items.keys().copied().collect();
        keys.sort_unstable();
        keys
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

pub(super) fn message_id(message: &Value) -> Option<&str> {
    message
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// 跟踪单通道草稿已确认水位（按字符推进或匹配累积思考快照，避免重复快照误把未确认后缀当新块双确认）。
#[derive(Default)]
struct Draft {
    body: String,
    confirmed: usize,
}

impl Draft {
    /// 按 Unicode 字符数推进已确认水位（供跨通道封口与 `TextOutput` 精确确认复用）。
    fn advance_chars(&mut self, chars: usize) {
        if chars == 0 || self.confirmed >= self.body.len() {
            return;
        }
        let unconfirmed = &self.body[self.confirmed..];
        match unconfirmed.char_indices().nth(chars) {
            Some((offset, _)) => self.confirmed += offset,
            None => self.confirmed = self.body.len(),
        }
    }

    /// 返回本次新增确认的思考字符数：优先匹配全文前缀，避免同一前缀快照重复到达时误确认后续未确认草稿。
    fn confirm(&mut self, snapshot: &str) -> usize {
        if snapshot.is_empty() {
            return 0;
        }
        let prev = self.confirmed;
        let unconfirmed = &self.body[prev..];
        if self.body.starts_with(snapshot) {
            self.confirmed = self.confirmed.max(snapshot.len());
        } else if unconfirmed.starts_with(snapshot) {
            self.confirmed += snapshot.len();
        } else if snapshot.starts_with(&self.body)
            || (!unconfirmed.is_empty() && snapshot.starts_with(unconfirmed))
        {
            self.confirmed = self.body.len();
        }
        self.body[prev..self.confirmed].chars().count()
    }

    fn confirm_all(&mut self) {
        self.confirmed = self.body.len();
    }

    fn pending_chars(&self) -> usize {
        self.body[self.confirmed..].chars().count()
    }
}

/// 单次正在进行的流式模型响应状态（以 LIFO `write_stack` 对齐前端 `rollbackParts` 尾部边界）。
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
    write_stack: Vec<(StreamChannel, usize)>,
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
            write_stack: Vec::new(),
        }
    }

    pub(super) fn new_synthetic(started_at: Instant) -> Self {
        let mut step = Self::new(started_at, None);
        step.synthetic = true;
        step
    }

    pub(super) fn observe_usage(&mut self, raw: &Value, is_final_output: bool) {
        let raw_input = raw.get("input_tokens").and_then(Value::as_u64);
        let cache_read = raw.get("cache_read_input_tokens").and_then(Value::as_u64);
        let cache_create = raw
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64);
        // 输入三元组须整体替换，避免缓存命中迁移时分字段独立 .max() 双倍虚增水位（V50-984）。
        if let Some(inp) = raw_input {
            let cand_read = cache_read.unwrap_or(0);
            let cand_create = cache_create.unwrap_or(0);
            let cand_total = inp.saturating_add(cand_read).saturating_add(cand_create);
            if !self.has_input || cand_total >= self.input_tokens() {
                self.has_input = true;
                self.raw_input_tokens = inp;
                self.cache_read_tokens = cand_read;
                self.cache_creation_tokens = cand_create;
            }
        } else {
            if let Some(n) = cache_read {
                self.cache_read_tokens = self.cache_read_tokens.max(n);
            }
            if let Some(n) = cache_create {
                self.cache_creation_tokens = self.cache_creation_tokens.max(n);
            }
        }
        if let Some(n) = raw.get("output_tokens").and_then(Value::as_u64) {
            if is_final_output {
                self.has_final_output = true;
            }
            self.output_tokens = self.output_tokens.max(n);
        }
    }

    /// 吸收同消息 `assistant` 快照上的缺失 `id`、模型与用量字段。
    pub(super) fn observe_assistant_snapshot(&mut self, msg_id: Option<&str>, message: &Value) {
        if self.synthetic || matches!((self.id.as_deref(), msg_id), (Some(a), Some(b)) if a != b) {
            return;
        }
        if self.id.is_none() {
            self.id = msg_id.map(str::to_owned);
        }
        if self.model.is_none()
            && let Some(model) = extract_model(message)
        {
            self.model = Some(model.to_owned());
        }
        if message
            .get("stop_reason")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            self.has_stop_reason = true;
        }
        if let Some(usage) = message.get("usage") {
            // 仅通过 assistant.usage 上报正数 output_tokens（缺 message_delta）时也标记终态输出（V50-990）。
            let has_out = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0);
            self.observe_usage(usage, has_out);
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

    fn record_write(&mut self, channel: StreamChannel, chars: usize) {
        if chars == 0 {
            return;
        }
        if let Some((last_ch, last_chars)) = self.write_stack.last_mut()
            && *last_ch == channel
        {
            *last_chars = last_chars.saturating_add(chars);
            return;
        }
        self.write_stack.push((channel, chars));
    }

    pub(super) fn push_text(&mut self, text: &str) {
        self.text.body.push_str(text);
        self.record_write(StreamChannel::Text, text.chars().count());
    }

    pub(super) fn push_thinking(&mut self, text: &str) {
        self.thinking.body.push_str(text);
        self.record_write(StreamChannel::Thinking, text.chars().count());
    }

    /// 推进已确认字符数并封口位于最后命中确认点之前的跨通道旧草稿：
    /// 仅在命中 `ch == channel` 项时提交 `drop_prefix`，严禁因余量吞噬尾部异通道项，
    /// 并返回被前置封口摘除的异通道字符数供调用方同步确认水位。
    fn consume_confirmed(&mut self, channel: StreamChannel, mut confirmed_chars: usize) -> usize {
        if confirmed_chars == 0 {
            return 0;
        }
        let mut drop_prefix = 0usize;
        let mut pending_other_chars = 0usize;
        let mut sealed_other_chars = 0usize;
        for idx in 0..self.write_stack.len() {
            let (ch, chars) = self.write_stack[idx];
            if ch != channel {
                pending_other_chars = pending_other_chars.saturating_add(chars);
                continue;
            }
            sealed_other_chars = sealed_other_chars.saturating_add(pending_other_chars);
            pending_other_chars = 0;
            if chars <= confirmed_chars {
                confirmed_chars -= chars;
                drop_prefix = idx + 1;
                if confirmed_chars == 0 {
                    break;
                }
            } else {
                self.write_stack[idx].1 -= confirmed_chars;
                drop_prefix = idx;
                break;
            }
        }
        if drop_prefix > 0 {
            self.write_stack.drain(..drop_prefix);
        }
        if sealed_other_chars > 0 {
            match channel {
                StreamChannel::Text => self.thinking.advance_chars(sealed_other_chars),
                StreamChannel::Thinking => self.text.advance_chars(sealed_other_chars),
            }
        }
        sealed_other_chars
    }

    /// 同步本帧文本与思考确认水位，返回因 `Thinking` 确认被前置封口的正文字数，供 `TextOutput` 同步推进。
    pub(super) fn confirm(
        &mut self,
        id: Option<&str>,
        content: &[Value],
        newly_confirmed_text_chars: usize,
    ) -> usize {
        if matches!((self.id.as_deref(), id), (Some(a), Some(b)) if a != b) {
            return 0;
        }
        if self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        if newly_confirmed_text_chars > 0 {
            self.text.advance_chars(newly_confirmed_text_chars);
            let _ = self.consume_confirmed(StreamChannel::Text, newly_confirmed_text_chars);
        }
        let thinking_blocks: Vec<&Value> = content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("thinking"))
            .collect();
        let thinking_snapshot: String = thinking_blocks
            .iter()
            .filter_map(|block| block.get("thinking").and_then(Value::as_str))
            .collect();
        let mut newly_confirmed_thinking = self.thinking.confirm(&thinking_snapshot);
        // 多块同前缀 thinking（如块 0="思A长"、块 1="思A"）在单块快照抵达时，若已确认前缀后仍余完整匹配，则推进确认。
        if newly_confirmed_thinking == 0
            && thinking_blocks.len() == 1
            && let Some(snap) = thinking_blocks[0].get("thinking").and_then(Value::as_str)
            && !snap.is_empty()
            && self.thinking.confirmed < self.thinking.body.len()
        {
            let unconfirmed = &self.thinking.body[self.thinking.confirmed..];
            if unconfirmed == snap {
                let prev = self.thinking.confirmed;
                self.thinking.confirmed = self.thinking.body.len();
                newly_confirmed_thinking = self.thinking.body[prev..].chars().count();
            }
        }
        self.consume_confirmed(StreamChannel::Thinking, newly_confirmed_thinking)
    }

    pub(super) fn confirm_tool_boundary(&mut self) {
        self.text.confirm_all();
        self.thinking.confirm_all();
        self.write_stack.clear();
    }

    /// 判断 `channel` 的全部未落定草稿是否严格位于写入栈顶（未被其他通道压在下方）。
    fn is_exclusively_at_top(&self, channel: StreamChannel) -> bool {
        self.write_stack
            .last()
            .is_some_and(|(ch, _)| *ch == channel)
            && self
                .write_stack
                .iter()
                .filter(|(ch, _)| *ch == channel)
                .count()
                == 1
    }

    /// 仅当 `channel` 独占 `write_stack` 栈顶且字符数足以覆盖时，才允许向前端发射回滚事件。
    pub(super) fn can_rollback_chars(&self, channel: StreamChannel, chars: usize) -> bool {
        chars > 0
            && self.is_exclusively_at_top(channel)
            && self
                .write_stack
                .last()
                .is_some_and(|&(_, top)| top >= chars)
    }

    pub(super) fn rollback_events(&self) -> Vec<DriverEvent> {
        self.write_stack
            .iter()
            .rev()
            .filter(|(_, chars)| *chars > 0)
            .map(|&(channel, chars)| DriverEvent::StreamRollback { channel, chars })
            .collect()
    }

    pub(super) fn has_unconfirmed_draft(&self, output: &TextOutput) -> bool {
        !self.synthetic
            && !self.has_stop_reason
            && !self.has_final_output
            && (!self.write_stack.is_empty()
                || output.pending_text_chars(self.id.as_deref()) > 0
                || self.text.pending_chars() > 0
                || self.thinking.pending_chars() > 0)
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

/// 识别 Claude Code 断流后合成收尾 `message_stop` 携带的 `abandoned_blocks` 标记。
pub(super) fn is_abandoned_stop(event: &Value) -> bool {
    match event.get("abandoned_blocks") {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(arr)) => !arr.is_empty(),
        _ => false,
    }
}

/// 跟踪单轮上下文水位（同 `msg_id` 严格单调递增，避免迟到快照倒退污染水位）。
#[derive(Default)]
pub(super) struct ContextTracker {
    last_used: Option<u64>,
    last_msg_id: Option<String>,
}

impl ContextTracker {
    pub(super) fn reset(&mut self) {
        self.last_used = None;
        self.last_msg_id = None;
    }

    pub(super) fn last_used(&self) -> Option<u64> {
        self.last_used
    }

    pub(super) fn observe(&mut self, msg_id: Option<&str>, used: u64) -> Option<DriverEvent> {
        let same_msg = msg_id.is_some() && self.last_msg_id.as_deref() == msg_id;
        if same_msg && self.last_used.is_some_and(|prev| used <= prev) {
            return None;
        }
        if self.last_used == Some(used) {
            if let Some(id) = msg_id {
                self.last_msg_id = Some(id.to_owned());
            }
            return None;
        }
        self.last_used = Some(used);
        if let Some(id) = msg_id {
            self.last_msg_id = Some(id.to_owned());
        }
        Some(DriverEvent::ContextUpdated { used, limit: None })
    }
}

/// 跟踪自动/手动上下文压缩状态与边界去重。
#[derive(Default)]
pub(super) struct CompactTracker {
    compacting: bool,
    emitted_in_cycle: bool,
    last_uuid: Option<String>,
}

impl CompactTracker {
    pub(super) fn reset_turn(&mut self) {
        self.compacting = false;
        self.emitted_in_cycle = false;
    }

    #[cfg(test)]
    pub(super) fn is_compacting(&self) -> bool {
        self.compacting
    }

    pub(super) fn on_status(&mut self, status: Option<&str>) {
        if status == Some("compacting") {
            if !self.compacting {
                self.compacting = true;
                self.emitted_in_cycle = false;
            }
        } else {
            self.compacting = false;
        }
    }

    pub(super) fn on_boundary(&mut self, uuid: Option<&str>) -> bool {
        self.compacting = false;
        let is_dup = match uuid {
            Some(id) => self.last_uuid.as_deref() == Some(id),
            None => self.emitted_in_cycle,
        };
        if is_dup {
            return false;
        }
        self.emitted_in_cycle = true;
        if let Some(id) = uuid {
            self.last_uuid = Some(id.to_owned());
        }
        true
    }
}
