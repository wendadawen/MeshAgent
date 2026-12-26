//! Codex 单轮流式草稿状态机：按 LIFO 写入栈追踪在途正文/思考与工具去重，遵守前端 `rollbackParts` 尾部边界。

use std::collections::{HashMap, HashSet, VecDeque};

use mesh_protocol::StreamChannel;
use serde_json::Value;

use super::error_map::ClassifiedCodexError;
use super::map::{TextCompletion, map_agent_message_completed};
use super::output_buf::CommandOutputBuffer;
use crate::traits::DriverEvent;

/// 超限不再保留完整副本，仅保留尾部锚点供封口完成帧精确补尾。
const MAX_PREFIX_BYTES: usize = 1024 * 1024;
const TAIL_ANCHOR_BYTES: usize = 1024;

struct DraftItem {
    id: Option<String>,
    chars: usize,
    bytes: usize,
    prefix: Option<String>,
    tail_anchor: String,
    partially_sealed: bool,
}

impl DraftItem {
    fn new(channel: StreamChannel, id: Option<&str>) -> Self {
        Self {
            id: id.map(str::to_owned),
            chars: 0,
            bytes: 0,
            prefix: (channel == StreamChannel::Text).then(String::new),
            tail_anchor: String::new(),
            partially_sealed: false,
        }
    }

    fn append(&mut self, id: Option<&str>, text: &str) {
        if self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        self.chars = self.chars.saturating_add(text.chars().count());
        self.bytes = self.bytes.saturating_add(text.len());
        if let Some(prefix) = &mut self.prefix {
            if prefix.len().saturating_add(text.len()) <= MAX_PREFIX_BYTES {
                prefix.push_str(text);
            } else {
                self.tail_anchor = suffix_utf8(prefix, TAIL_ANCHOR_BYTES).to_owned();
                append_tail_anchor(&mut self.tail_anchor, text);
                self.prefix = None;
            }
        } else {
            append_tail_anchor(&mut self.tail_anchor, text);
        }
    }
}

fn suffix_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) && start < s.len() {
        start += 1;
    }
    &s[start..]
}

fn append_tail_anchor(anchor: &mut String, text: &str) {
    if text.len() >= TAIL_ANCHOR_BYTES {
        *anchor = suffix_utf8(text, TAIL_ANCHOR_BYTES).to_owned();
        return;
    }
    anchor.push_str(text);
    if anchor.len() > TAIL_ANCHOR_BYTES {
        let keep = suffix_utf8(anchor, TAIL_ANCHOR_BYTES).to_owned();
        *anchor = keep;
    }
}

struct SealedDraft {
    prefix: Option<String>,
    total_bytes: usize,
    tail_anchor: String,
}

/// 单轮流式草稿与完成去重状态（归属 `CodexState`，随每轮起止统一复位）。
#[derive(Default)]
pub(crate) struct CodexTurnStream {
    active_text: Option<DraftItem>,
    active_thinking: Option<DraftItem>,
    /// 未落定草稿通道的连续写入栈（严格对应时间线末尾未落定块序列，供 LIFO 回滚）。
    write_stack: Vec<(StreamChannel, usize)>,
    /// 已越过通道或工具边界但还未收到完成帧的具名正文，仅可补尾，不再允许跨界回滚。
    sealed_text: HashMap<String, SealedDraft>,
    /// 已封口的匿名 (`id: None`) 正文队列（FIFO），防止连续两条匿名消息相互覆盖。
    sealed_anon_text: VecDeque<SealedDraft>,
    /// 正常完成与回滚的条目均已终结，不再接受该编号的任何迟到帧。
    closed_text_ids: HashSet<String>,
    closed_thinking_ids: HashSet<String>,
    started_tools: HashSet<String>,
    completed_tools: HashSet<String>,
    command_outputs: CommandOutputBuffer,
    reset_emitted: bool,
    last_error: Option<ClassifiedCodexError>,
}

impl CodexTurnStream {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// 记录本轮非重试 `error` 通知的结构化归类（保留已触发的 `reset_thread` 标记，供 `turn/completed` 闭环）。
    pub(crate) fn record_error(&mut self, mut err: ClassifiedCodexError) {
        if self
            .last_error
            .as_ref()
            .is_some_and(|prev| prev.reset_thread)
        {
            err.reset_thread = true;
        }
        self.last_error = Some(err);
    }

    pub(crate) fn take_last_error(&mut self) -> Option<ClassifiedCodexError> {
        self.last_error.take()
    }

    fn closed_ids(&mut self, channel: StreamChannel) -> &mut HashSet<String> {
        match channel {
            StreamChannel::Text => &mut self.closed_text_ids,
            StreamChannel::Thinking => &mut self.closed_thinking_ids,
        }
    }

    fn store_sealed_text(&mut self, draft: DraftItem) {
        let entry = SealedDraft {
            prefix: draft.prefix,
            total_bytes: draft.bytes,
            tail_anchor: draft.tail_anchor,
        };
        match draft.id {
            Some(id) => {
                self.sealed_text.insert(id, entry);
            }
            None => self.sealed_anon_text.push_back(entry),
        }
    }

    fn take_sealed_text(&mut self, id: Option<&str>) -> Option<SealedDraft> {
        match id {
            Some(id) => self.sealed_text.remove(id),
            None => self.sealed_anon_text.pop_front(),
        }
    }

    fn seal_all_drafts(&mut self) {
        if let Some(draft) = self.active_text.take()
            && (draft.chars > 0 || draft.partially_sealed)
        {
            self.store_sealed_text(draft);
        }
        self.active_thinking = None;
        self.write_stack.clear();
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

    /// 判断 `channel` 的全部未落定草稿是否严格位于写入栈顶（没有被其它通道压在下方）。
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

    /// 将 `channel` 及其下方被压住的所有草稿封口（不再允许越过已封口块跨界回滚）。
    /// 仅对栈顶剩余切片不再包含的通道执行封口，绝不提前将仍在途的 `thinking` 写入 `closed_thinking_ids`。
    fn seal_up_through(&mut self, channel: StreamChannel) {
        let Some(pos) = self.write_stack.iter().rposition(|(ch, _)| *ch == channel) else {
            match channel {
                StreamChannel::Text => {
                    if let Some(draft) = self.active_text.take()
                        && (draft.chars > 0 || draft.partially_sealed)
                    {
                        self.store_sealed_text(draft);
                    }
                }
                StreamChannel::Thinking => {
                    self.active_thinking = None;
                }
            }
            return;
        };
        let mut drained_text = 0usize;
        let mut drained_thinking = 0usize;
        for (ch, chars) in self.write_stack.drain(..=pos) {
            match ch {
                StreamChannel::Text => drained_text = drained_text.saturating_add(chars),
                StreamChannel::Thinking => {
                    drained_thinking = drained_thinking.saturating_add(chars);
                }
            }
        }
        if drained_text > 0 {
            if self
                .write_stack
                .iter()
                .any(|(ch, _)| *ch == StreamChannel::Text)
            {
                if let Some(draft) = self.active_text.as_mut() {
                    draft.chars = draft.chars.saturating_sub(drained_text);
                    draft.partially_sealed = true;
                }
            } else if let Some(draft) = self.active_text.take()
                && (draft.chars > 0 || draft.partially_sealed)
            {
                self.store_sealed_text(draft);
            }
        }
        if drained_thinking > 0 {
            if self
                .write_stack
                .iter()
                .any(|(ch, _)| *ch == StreamChannel::Thinking)
            {
                if let Some(draft) = self.active_thinking.as_mut() {
                    draft.chars = draft.chars.saturating_sub(drained_thinking);
                }
            } else {
                self.active_thinking = None;
            }
        }
    }

    /// 统一分派 Codex 需参与草稿状态机的流式通知（`error` 与正文/思考增量）；返回 `None` 表示非此类通知。
    pub(crate) fn handle_stream_notification(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Option<Vec<DriverEvent>> {
        match method {
            "error" => Some(self.on_error(params)),
            "item/agentMessage/delta" => Some(
                params
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|text| self.on_delta(StreamChannel::Text, params, text.to_owned()))
                    .unwrap_or_default(),
            ),
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => Some(
                params
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|text| self.on_delta(StreamChannel::Thinking, params, text.to_owned()))
                    .unwrap_or_default(),
            ),
            "item/commandExecution/outputDelta" => {
                if let (Some(id), Some(delta)) = (
                    non_empty_id(params.get("itemId").or_else(|| params.get("item_id"))),
                    params.get("delta").and_then(Value::as_str),
                ) {
                    self.command_outputs.append(id, delta);
                }
                Some(Vec::new())
            }
            _ => None,
        }
    }

    /// 处理 `item/started`：返回需先执行的草稿回滚事件，以及是否放行工具启动事件（防同 `call_id` 重复卡片）。
    pub(crate) fn on_item_started(&mut self, params: &Value) -> (Vec<DriverEvent>, bool) {
        let Some(item) = params.get("item") else {
            return (Vec::new(), true);
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let id = non_empty_id(item.get("id"));
        if kind.eq_ignore_ascii_case("agentMessage") {
            let out = self.begin_draft(StreamChannel::Text, id);
            return (out, false);
        }
        if kind.eq_ignore_ascii_case("reasoning") {
            let out = self.begin_draft(StreamChannel::Thinking, id);
            return (out, false);
        }
        if is_tool_item(kind) {
            self.seal_all_drafts();
            let allow = match id {
                Some(call_id) => {
                    !self.completed_tools.contains(call_id)
                        && self.started_tools.insert(call_id.to_owned())
                }
                None => true,
            };
            return (Vec::new(), allow);
        }
        (Vec::new(), true)
    }

    /// 处理正文或思考流式增量：若前一条未落定草稿被新 `itemId` 替代，仅在该通道仍居栈顶时回滚，否则封口。
    pub(crate) fn on_delta(
        &mut self,
        channel: StreamChannel,
        params: &Value,
        text: String,
    ) -> Vec<DriverEvent> {
        if text.is_empty() {
            return Vec::new();
        }
        let item_id = non_empty_id(params.get("itemId").or_else(|| params.get("item_id")));
        if item_id.is_some_and(|id| self.closed_ids(channel).contains(id)) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.is_superseded(channel, item_id) {
            out.extend(self.retire_or_seal_on_supersede(channel));
        }
        let chars = text.chars().count();
        if self.slot_ref(channel).is_none() {
            let draft = self.new_draft(channel, item_id);
            *self.slot_mut(channel) = Some(draft);
        }
        if let Some(draft) = self.slot_mut(channel).as_mut() {
            draft.append(item_id, &text);
        }
        self.record_write(channel, chars);
        out.push(match channel {
            StreamChannel::Text => DriverEvent::TextDelta { text },
            StreamChannel::Thinking => DriverEvent::ThinkingDelta { text },
        });
        out
    }

    /// 取出完成命令对应的流式输出缓冲（用于 `aggregatedOutput` 缺失时回填）。
    pub(super) fn take_command_output(&mut self, params: &Value) -> Option<String> {
        let item = params.get("item")?;
        if item.get("type").and_then(Value::as_str) != Some("commandExecution") {
            return None;
        }
        let id = non_empty_id(item.get("id"))?;
        self.command_outputs.take(id)
    }

    /// 标记本轮已发出 `SessionReset`，避免 `error` 与 `turn/completed` 重复触发。
    pub(super) fn claim_reset_emitted(&mut self) -> bool {
        if self.reset_emitted {
            return false;
        }
        self.reset_emitted = true;
        true
    }

    pub(super) fn was_reset_emitted(&self) -> bool {
        self.reset_emitted
    }

    /// 消费工具完成去重权：重复的 `item/completed` 返回 `false`，杜绝双发 `ToolFinished`。
    pub(super) fn claim_tool_completion(&mut self, params: &Value) -> bool {
        let Some(item) = params.get("item") else {
            return true;
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if !is_tool_item(kind) {
            return true;
        }
        // 缺失前置 item/started 时完成帧仍必须封口草稿，防跨工具回滚。
        self.seal_all_drafts();
        let Some(call_id) = non_empty_id(item.get("id")) else {
            return true;
        };
        if self.completed_tools.contains(call_id) {
            return false;
        }
        self.completed_tools.insert(call_id.to_owned());
        self.started_tools.remove(call_id);
        true
    }

    pub(super) fn completion_events(&mut self, params: &Value) -> Vec<DriverEvent> {
        let completion = self.on_item_completed_inner(params);
        let events = map_agent_message_completed(params, completion);
        if events
            .iter()
            .any(|event| matches!(event, DriverEvent::TextDelta { .. }))
        {
            self.seal_all_drafts();
        }
        events
    }

    /// 已终结的编号先拦截，不能碰到重试中的新草稿；直接调用 `on_item_completed` 时同步记录终态防僵尸 ToolStarted。
    #[cfg(test)]
    pub(super) fn on_item_completed(&mut self, params: &Value) -> TextCompletion {
        let _ = self.claim_tool_completion(params);
        self.on_item_completed_inner(params)
    }

    pub(super) fn on_item_completed_inner(&mut self, params: &Value) -> TextCompletion {
        let Some(item) = params.get("item") else {
            return TextCompletion::Skip;
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let id = non_empty_id(item.get("id"));
        if kind.eq_ignore_ascii_case("agentMessage") {
            if id.is_some_and(|id| !self.closed_text_ids.insert(id.to_owned())) {
                return TextCompletion::Skip;
            }
            if !self.is_superseded(StreamChannel::Text, id) {
                let at_top = self.is_exclusively_at_top(StreamChannel::Text);
                if let Some(draft) = self.active_text.take() {
                    self.seal_up_through(StreamChannel::Text);
                    if draft.chars > 0 || draft.partially_sealed {
                        return TextCompletion::Streamed {
                            prefix: draft.prefix,
                            tail_chars: (at_top && !draft.partially_sealed).then_some(draft.chars),
                            streamed_bytes: draft.bytes,
                            tail_anchor: (!draft.tail_anchor.is_empty())
                                .then_some(draft.tail_anchor),
                        };
                    }
                }
            }
            if let Some(sealed) = self.take_sealed_text(id) {
                return TextCompletion::Streamed {
                    prefix: sealed.prefix,
                    tail_chars: None,
                    streamed_bytes: sealed.total_bytes,
                    tail_anchor: (!sealed.tail_anchor.is_empty()).then_some(sealed.tail_anchor),
                };
            }
            return TextCompletion::Fresh;
        }
        if kind.eq_ignore_ascii_case("reasoning") {
            if id.is_none_or(|id| self.closed_thinking_ids.insert(id.to_owned()))
                && !self.is_superseded(StreamChannel::Thinking, id)
            {
                let _ = self.active_thinking.take();
                self.seal_up_through(StreamChannel::Thinking);
            }
        } else if is_tool_item(kind) {
            // 缺失前置 item/started 时完成帧仍必须封口草稿，防跨工具回滚。
            self.seal_all_drafts();
        }
        TextCompletion::Skip
    }

    /// 处理 Codex `error` 通知：仅当 `willRetry == true` 时严格按 LIFO 栈序撤回尚未落定的草稿。
    pub(crate) fn on_error(&mut self, params: &Value) -> Vec<DriverEvent> {
        let will_retry = params
            .get("willRetry")
            .or_else(|| params.get("will_retry"))
            .and_then(Value::as_bool)
            == Some(true);
        if !will_retry {
            return Vec::new();
        }
        if let Some(draft) = self.active_text.take()
            && let Some(id) = draft.id
        {
            self.closed_text_ids.insert(id);
        }
        if let Some(draft) = self.active_thinking.take()
            && let Some(id) = draft.id
        {
            self.closed_thinking_ids.insert(id);
        }
        let mut out = Vec::with_capacity(self.write_stack.len());
        while let Some((channel, chars)) = self.write_stack.pop() {
            if chars > 0 {
                out.push(DriverEvent::StreamRollback { channel, chars });
            }
        }
        out
    }

    fn new_draft(&mut self, channel: StreamChannel, id: Option<&str>) -> DraftItem {
        let mut draft = DraftItem::new(channel, id);
        // 仅具名条目才可跨边界继承已封口前缀，禁止匿名 (`None`) 新消息错接上一段正文。
        if channel == StreamChannel::Text
            && let Some(id) = id
            && let Some(sealed) = self.sealed_text.remove(id)
        {
            draft.prefix = sealed.prefix;
            draft.bytes = sealed.total_bytes;
            draft.tail_anchor = sealed.tail_anchor;
            draft.partially_sealed = true;
        }
        draft
    }

    fn begin_draft(&mut self, channel: StreamChannel, id: Option<&str>) -> Vec<DriverEvent> {
        let mut out = Vec::new();
        let same = self
            .slot_ref(channel)
            .is_some_and(|draft| id.is_some() && draft.id.as_deref() == id);
        if same || id.is_some_and(|id| self.closed_ids(channel).contains(id)) {
            return out;
        }
        if self.slot_ref(channel).is_some() {
            out.extend(self.retire_or_seal_on_supersede(channel));
        }
        let draft = self.new_draft(channel, id);
        *self.slot_mut(channel) = Some(draft);
        out
    }

    fn retire_or_seal_on_supersede(&mut self, channel: StreamChannel) -> Option<DriverEvent> {
        let draft = self.slot_ref(channel)?;
        if draft.chars == 0 && !draft.partially_sealed {
            let taken = self.slot_mut(channel).take()?;
            if let Some(id) = taken.id {
                self.closed_ids(channel).insert(id);
            }
            return None;
        }
        if !draft.partially_sealed && self.is_exclusively_at_top(channel) {
            let taken = self.slot_mut(channel).take()?;
            if let Some(id) = taken.id {
                self.closed_ids(channel).insert(id);
            }
            let (_, stack_chars) = self.write_stack.pop()?;
            return (stack_chars > 0).then_some(DriverEvent::StreamRollback {
                channel,
                chars: stack_chars,
            });
        }
        // 该通道已被另一通道压在栈下，越界回滚会被前端 rollbackParts 拦截，必须原地封口不发跨界回滚。
        let superseded_thinking_id = (channel == StreamChannel::Thinking)
            .then(|| self.active_thinking.as_ref().and_then(|d| d.id.clone()))
            .flatten();
        self.seal_up_through(channel);
        if let Some(id) = superseded_thinking_id {
            self.closed_thinking_ids.insert(id);
        }
        None
    }

    fn is_superseded(&self, channel: StreamChannel, item_id: Option<&str>) -> bool {
        let Some(new_id) = item_id else {
            return false;
        };
        self.slot_ref(channel)
            .and_then(|draft| draft.id.as_deref())
            .is_some_and(|old_id| old_id != new_id)
    }

    fn slot_ref(&self, channel: StreamChannel) -> Option<&DraftItem> {
        match channel {
            StreamChannel::Text => self.active_text.as_ref(),
            StreamChannel::Thinking => self.active_thinking.as_ref(),
        }
    }

    fn slot_mut(&mut self, channel: StreamChannel) -> &mut Option<DraftItem> {
        match channel {
            StreamChannel::Text => &mut self.active_text,
            StreamChannel::Thinking => &mut self.active_thinking,
        }
    }
}

fn non_empty_id(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn is_tool_item(kind: &str) -> bool {
    matches!(
        kind,
        "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
    )
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
