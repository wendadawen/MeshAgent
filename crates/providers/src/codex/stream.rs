//! Codex 单轮流式草稿状态机：追踪在途正文/思考与工具去重，精准撤回断流重试前的未落定草稿。

use std::collections::HashSet;

use mesh_protocol::StreamChannel;
use serde_json::Value;

use crate::traits::DriverEvent;

struct DraftItem {
    id: Option<String>,
    chars: usize,
}

/// 单轮流式草稿与完成去重状态（归属 `CodexState`，随每轮起止统一复位）。
#[derive(Default)]
pub(crate) struct CodexTurnStream {
    active_text: Option<DraftItem>,
    active_thinking: Option<DraftItem>,
    streamed_text_ids: HashSet<String>,
    completed_text_ids: HashSet<String>,
    started_tools: HashSet<String>,
    streamed_any_text: bool,
    saw_text_item_id: bool,
}

impl CodexTurnStream {
    pub(crate) fn reset(&mut self) {
        self.active_text = None;
        self.active_thinking = None;
        self.streamed_text_ids.clear();
        self.completed_text_ids.clear();
        self.started_tools.clear();
        self.streamed_any_text = false;
        self.saw_text_item_id = false;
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
            self.active_text = None;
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
        let mut out = Vec::new();
        if self.is_superseded(channel, item_id) {
            out.extend(self.rollback_channel(channel));
        }
        let slot = self.slot_mut(channel);
        match slot {
            Some(draft) => {
                if draft.id.is_none()
                    && let Some(id) = item_id
                {
                    draft.id = Some(id.to_owned());
                }
                draft.chars = draft.chars.saturating_add(text.chars().count());
            }
            None => {
                *slot = Some(DraftItem {
                    id: item_id.map(str::to_owned),
                    chars: text.chars().count(),
                });
            }
        }
        if channel == StreamChannel::Text {
            self.streamed_any_text = true;
            if let Some(id) = item_id {
                self.saw_text_item_id = true;
                self.streamed_text_ids.insert(id.to_owned());
            }
        }
        out.push(match channel {
            StreamChannel::Text => DriverEvent::TextDelta { text },
            StreamChannel::Thinking => DriverEvent::ThinkingDelta { text },
        });
        out
    }

    /// 处理 `item/completed`：提交对应草稿，并返回 `(skip_duplicate_agent_message, already_streamed)`。
    pub(crate) fn on_item_completed(&mut self, params: &Value) -> (bool, bool) {
        let Some(item) = params.get("item") else {
            return (false, false);
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let id = non_empty_id(item.get("id"));
        if kind.eq_ignore_ascii_case("agentMessage") {
            self.commit_draft(StreamChannel::Text, id);
            if let Some(msg_id) = id
                && !self.completed_text_ids.insert(msg_id.to_owned())
            {
                return (true, true);
            }
            let already_streamed = match id {
                Some(msg_id) if self.saw_text_item_id => self.streamed_text_ids.remove(msg_id),
                _ => self.streamed_any_text,
            };
            return (false, already_streamed);
        }
        if kind.eq_ignore_ascii_case("reasoning") {
            self.commit_draft(StreamChannel::Thinking, id);
            return (false, false);
        }
        if is_tool_item(kind)
            && let Some(call_id) = id
        {
            self.started_tools.remove(call_id);
        }
        (false, false)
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
        if same {
            return out;
        }
        if self.slot_ref(channel).is_some() {
            out.extend(self.rollback_channel(channel));
        }
        *self.slot_mut(channel) = Some(DraftItem {
            id: id.map(str::to_owned),
            chars: 0,
        });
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

    fn commit_draft(&mut self, channel: StreamChannel, id: Option<&str>) {
        let matches = self
            .slot_ref(channel)
            .is_some_and(|draft| match (draft.id.as_deref(), id) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            });
        if matches {
            *self.slot_mut(channel) = None;
        }
    }

    fn rollback_channel(&mut self, channel: StreamChannel) -> Option<DriverEvent> {
        let draft = self.slot_mut(channel).take()?;
        if channel == StreamChannel::Text {
            if let Some(id) = draft.id.as_deref() {
                self.streamed_text_ids.remove(id);
            }
            if self.streamed_text_ids.is_empty() {
                self.streamed_any_text = false;
            }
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
            (false, true)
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
            (false, false)
        );
        // 同一 item/completed 重发被精确拦截。
        assert_eq!(
            stream.on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m3" } })),
            (true, true)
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
}
