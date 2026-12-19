//! Codex 单轮流式草稿状态机：追踪在途正文/思考与工具去重，精准撤回断流重试前的未落定草稿。

use std::collections::{HashMap, HashSet};

use mesh_protocol::StreamChannel;
use serde_json::Value;

use super::error_map::ClassifiedCodexError;
use super::map::{TextCompletion, map_agent_message_completed};
use super::output_buf::CommandOutputBuffer;
use crate::traits::DriverEvent;

/// 超限不再保留副本，仍记录准确字符数，尾部可用完整快照替换。
const MAX_PREFIX_BYTES: usize = 1024 * 1024;

struct DraftItem {
    id: Option<String>,
    chars: usize,
    prefix: Option<String>,
}

impl DraftItem {
    fn new(channel: StreamChannel, id: Option<&str>) -> Self {
        Self {
            id: id.map(str::to_owned),
            chars: 0,
            prefix: (channel == StreamChannel::Text).then(String::new),
        }
    }

    fn append(&mut self, id: Option<&str>, text: &str) {
        if self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        self.chars = self.chars.saturating_add(text.chars().count());
        if let Some(prefix) = &mut self.prefix {
            if prefix.len().saturating_add(text.len()) <= MAX_PREFIX_BYTES {
                prefix.push_str(text);
            } else {
                self.prefix = None;
            }
        }
    }
}

/// 单轮流式草稿与完成去重状态（归属 `CodexState`，随每轮起止统一复位）。
#[derive(Default)]
pub(crate) struct CodexTurnStream {
    active_text: Option<DraftItem>,
    active_thinking: Option<DraftItem>,
    // 已越过工具边界但还未收到完成帧的正文，仅可补尾，不再允许回滚。
    sealed_text: HashMap<Option<String>, Option<String>>,
    // 正常完成与回滚的条目均已终结，不再接受该编号的任何迟到帧。
    closed_text_ids: HashSet<String>,
    closed_thinking_ids: HashSet<String>,
    started_tools: HashSet<String>,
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

    fn seal_text(&mut self) {
        if let Some(draft) = self.active_text.take()
            && draft.chars > 0
        {
            self.sealed_text.insert(draft.id, draft.prefix);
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
            // 工具调用是天然步骤边界：此前草稿视为已提交，避免后续重试越界误撤工具前正文。
            self.seal_text();
            self.active_thinking = None;
            let allow = match id {
                Some(call_id) => self.started_tools.insert(call_id.to_owned()),
                None => true,
            };
            return (Vec::new(), allow);
        }
        (Vec::new(), true)
    }

    /// 处理正文或思考流式增量：若前一条未落定草稿被新 `itemId` 替代，先回滚旧草稿再发射新增量。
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
            out.extend(self.rollback_channel(channel));
        }
        self.slot_mut(channel)
            .get_or_insert_with(|| DraftItem::new(channel, item_id))
            .append(item_id, &text);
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

    pub(super) fn completion_events(&mut self, params: &Value) -> Vec<DriverEvent> {
        let completion = self.on_item_completed(params);
        let events = map_agent_message_completed(params, completion);
        if events
            .iter()
            .any(|event| matches!(event, DriverEvent::TextDelta { .. }))
        {
            // 若另一条非流式正文插到了尾部，旧草稿已不可再从尾部撤销。
            self.seal_text();
        }
        events
    }

    /// 已终结的编号先拦截，不能碰到重试中的新草稿。
    pub(super) fn on_item_completed(&mut self, params: &Value) -> TextCompletion {
        let Some(item) = params.get("item") else {
            return TextCompletion::Skip;
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let id = non_empty_id(item.get("id"));
        if kind.eq_ignore_ascii_case("agentMessage") {
            if id.is_some_and(|id| !self.closed_text_ids.insert(id.to_owned())) {
                return TextCompletion::Skip;
            }
            if let Some(draft) = self.take_matching(StreamChannel::Text, id)
                && draft.chars > 0
            {
                return TextCompletion::Streamed {
                    prefix: draft.prefix,
                    tail_chars: Some(draft.chars),
                };
            }
            if let Some(prefix) = self.sealed_text.remove(&id.map(str::to_owned)) {
                return TextCompletion::Streamed {
                    prefix,
                    tail_chars: None,
                };
            }
            return TextCompletion::Fresh;
        }
        if kind.eq_ignore_ascii_case("reasoning") {
            if id.is_none_or(|id| self.closed_thinking_ids.insert(id.to_owned())) {
                self.take_matching(StreamChannel::Thinking, id);
            }
        } else if is_tool_item(kind)
            && let Some(call_id) = id
        {
            self.started_tools.remove(call_id);
        }
        TextCompletion::Skip
    }

    /// 处理 Codex `error` 通知：仅当 `willRetry == true` 时撤回尚未落定的草稿（先正文后思考）。
    pub(crate) fn on_error(&mut self, params: &Value) -> Vec<DriverEvent> {
        let will_retry = params
            .get("willRetry")
            .or_else(|| params.get("will_retry"))
            .and_then(Value::as_bool)
            == Some(true);
        if !will_retry {
            return Vec::new();
        }
        let mut out = Vec::new();
        out.extend(self.rollback_channel(StreamChannel::Text));
        out.extend(self.rollback_channel(StreamChannel::Thinking));
        out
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
            out.extend(self.rollback_channel(channel));
        }
        *self.slot_mut(channel) = Some(DraftItem::new(channel, id));
        out
    }

    fn is_superseded(&self, channel: StreamChannel, item_id: Option<&str>) -> bool {
        let Some(new_id) = item_id else {
            return false;
        };
        self.slot_ref(channel)
            .and_then(|draft| draft.id.as_deref())
            .is_some_and(|old_id| old_id != new_id)
    }

    fn take_matching(&mut self, channel: StreamChannel, id: Option<&str>) -> Option<DraftItem> {
        if self.is_superseded(channel, id) {
            return None;
        }
        self.slot_mut(channel).take()
    }

    fn rollback_channel(&mut self, channel: StreamChannel) -> Option<DriverEvent> {
        let draft = self.slot_mut(channel).take()?;
        if let Some(id) = draft.id {
            self.closed_ids(channel).insert(id);
        }
        (draft.chars > 0).then_some(DriverEvent::StreamRollback {
            channel,
            chars: draft.chars,
        })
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
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn will_retry_rolls_back_only_uncommitted_drafts_preserving_committed_text() {
        let mut stream = CodexTurnStream::default();
        // 第一段播报正常落定。
        let _ = stream.on_item_started(&json!({ "item": { "type": "agentMessage", "id": "m1" } }));
        let _ = stream.on_delta(
            StreamChannel::Text,
            &json!({ "itemId": "m1" }),
            "先查进度。".into(),
        );
        assert_eq!(
            stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m1" } })),
            TextCompletion::Streamed {
                prefix: Some("先查进度。".into()),
                tail_chars: Some(5)
            }
        );

        // 第二段正式汇总流式半截后遇到上游断流重试（含 emoji 验证 Unicode 标量值计数）。
        let _ = stream.on_item_started(&json!({ "item": { "type": "agentMessage", "id": "m2" } }));
        let _ = stream.on_delta(
            StreamChannel::Text,
            &json!({ "itemId": "m2" }),
            "草稿⭐🚀".into(),
        );
        let rollbacks =
            stream.on_error(&json!({ "willRetry": true, "error": { "message": "eof" } }));
        assert!(matches!(
            rollbacks.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 4
            }]
        ));

        // 若重试改走非流式 item/completed 回退，不得被已撤回草稿的脏标记吞掉。
        assert_eq!(
            stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m3" } })),
            TextCompletion::Fresh
        );
        // 同一 item/completed 重发被精确拦截。
        assert_eq!(
            stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m3" } })),
            TextCompletion::Skip
        );
    }

    #[test]
    fn will_retry_rolls_back_text_before_thinking_and_ignores_fatal_errors() {
        let mut stream = CodexTurnStream::default();
        let _ = stream.on_delta(
            StreamChannel::Thinking,
            &json!({ "itemId": "r1" }),
            "思考中".into(),
        );
        let _ = stream.on_delta(
            StreamChannel::Text,
            &json!({ "itemId": "m1" }),
            "正文半截".into(),
        );
        // 非重试错误不撤回已输出部分内容。
        assert!(stream.on_error(&json!({ "willRetry": false })).is_empty());
        // 重试错误先撤正文再撤思考。
        let rollbacks = stream.on_error(&json!({ "willRetry": true }));
        assert!(matches!(
            rollbacks.as_slice(),
            [
                DriverEvent::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 4
                },
                DriverEvent::StreamRollback {
                    channel: StreamChannel::Thinking,
                    chars: 3
                }
            ]
        ));
    }

    #[test]
    fn superseded_uncompleted_item_and_duplicate_tool_start_are_handled() {
        let mut stream = CodexTurnStream::default();
        let _ = stream.on_delta(
            StreamChannel::Text,
            &json!({ "itemId": "m1" }),
            "旧草稿".into(),
        );
        let events = stream.on_delta(
            StreamChannel::Text,
            &json!({ "itemId": "m2" }),
            "新正文".into(),
        );
        assert!(matches!(
            events.as_slice(),
            [
                DriverEvent::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 3
                },
                DriverEvent::TextDelta { text }
            ] if text == "新正文"
        ));

        // 同 call_id 重复 tool item/started 仅首次放行，且工具启动自动提交前序草稿。
        let (_, first) =
            stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "c1" } }));
        let (_, second) =
            stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "c1" } }));
        assert!(first);
        assert!(!second);
        assert!(stream.on_error(&json!({ "willRetry": true })).is_empty());
    }

    #[test]
    fn late_rolled_back_frames_never_touch_replacement_drafts() {
        for (channel, kind) in [
            (StreamChannel::Text, "agentMessage"),
            (StreamChannel::Thinking, "reasoning"),
        ] {
            let mut stream = CodexTurnStream::default();
            stream.on_delta(channel, &json!({"itemId":"a"}), "旧".into());
            stream.on_error(&json!({"willRetry":true}));
            stream.on_delta(channel, &json!({"itemId":"b"}), "新🚀".into());
            let stale = json!({"item":{"type":kind,"id":"a","text":"旧答案"}});
            let (changes, allow) = stream.on_item_started(&stale);
            assert!(changes.is_empty() && !allow);
            assert!(
                stream
                    .on_delta(channel, &json!({"itemId":"a"}), "迟到".into())
                    .is_empty()
            );
            assert!(stream.completion_events(&stale).is_empty());
            let rollbacks = stream.on_error(&json!({"willRetry":true}));
            assert!(
                matches!(rollbacks.as_slice(), [DriverEvent::StreamRollback{channel:c, chars:2}] if *c == channel)
            );
            stream.reset();
            assert_eq!(
                stream
                    .on_delta(channel, &json!({"itemId":"a"}), "新轮".into())
                    .len(),
                1
            );
        }
    }

    #[test]
    fn completion_repairs_only_missing_suffix_or_replaces_mismatched_tail() {
        let mut stream = CodexTurnStream::default();
        let params = json!({"itemId":"m"});
        stream.on_delta(StreamChannel::Text, &params, "开".into());
        stream.on_delta(StreamChannel::Text, &params, "始🚀".into());
        let done =
            json!({"item":{"type":"agentMessage", "id":"m", "content":[{"text":"开始🚀结束"}]}});
        assert!(
            matches!(stream.completion_events(&done).as_slice(), [DriverEvent::TextDelta{text}] if text == "结束")
        );
        assert!(stream.completion_events(&done).is_empty());
        stream.on_delta(StreamChannel::Text, &json!({"itemId":"n"}), "原稿🚀".into());
        let done = json!({"item":{"type":"agentMessage", "id":"n", "text":"改稿"}});
        assert!(
            matches!(stream.completion_events(&done).as_slice(), [DriverEvent::StreamRollback{channel:StreamChannel::Text,chars:3},DriverEvent::TextDelta{text}] if text == "改稿")
        );
        assert!(stream.on_error(&json!({"willRetry":true})).is_empty());
    }

    #[test]
    fn mismatched_completed_item_after_tool_never_withdraws_new_text() {
        let mut stream = CodexTurnStream::default();
        stream.on_delta(StreamChannel::Text, &json!({"itemId":"old"}), "原稿".into());
        stream.on_item_started(&json!({"item":{"type":"commandExecution","id":"tool"}}));
        stream.on_delta(StreamChannel::Text, &json!({"itemId":"new"}), "新".into());
        let done = json!({"item":{"type":"agentMessage", "id":"old", "text":"另一版"}});
        assert!(stream.completion_events(&done).is_empty());
        assert!(matches!(
            stream.on_error(&json!({"willRetry":true})).as_slice(),
            [DriverEvent::StreamRollback { chars: 1, .. }]
        ));
    }

    #[test]
    fn oversized_prefix_drops_copy_but_keeps_rollback_count() {
        let mut stream = CodexTurnStream::default();
        let size = MAX_PREFIX_BYTES + 1;
        stream.on_delta(
            StreamChannel::Text,
            &json!({"itemId":"x"}),
            "x".repeat(size),
        );
        assert!(
            stream
                .active_text
                .as_ref()
                .is_some_and(|draft| draft.prefix.is_none())
        );
        let done = json!({"item":{"type":"agentMessage", "id":"x", "text":"完整正文"}});
        assert!(
            matches!(stream.completion_events(&done).as_slice(), [DriverEvent::StreamRollback{chars,..},DriverEvent::TextDelta{text}] if *chars == size && text == "完整正文")
        );
    }

    #[test]
    fn dispatches_text_and_reasoning_delta_notifications() {
        let mut stream = CodexTurnStream::default();
        let text = stream
            .handle_stream_notification("item/agentMessage/delta", &json!({ "delta": "你好" }))
            .expect("正文增量");
        assert!(matches!(text.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));

        for method in [
            "item/reasoning/summaryTextDelta",
            "item/reasoning/textDelta",
        ] {
            let thinking = stream
                .handle_stream_notification(method, &json!({ "delta": "思路" }))
                .expect("思考增量");
            assert!(
                matches!(thinking.as_slice(), [DriverEvent::ThinkingDelta { text }] if text == "思路")
            );
        }

        assert!(
            stream
                .handle_stream_notification("item/agentMessage/delta", &json!({ "delta": "" }))
                .expect("空增量")
                .is_empty()
        );
        assert!(
            stream
                .handle_stream_notification("thread/tokenUsage/updated", &json!({}))
                .is_none()
        );
    }
}
