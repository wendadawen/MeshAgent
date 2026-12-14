//! 单轮 ACP 入站状态。原生会话、连接、工具引用与待确认的错误帧只在本轮有效。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mesh_protocol::ErrorPayload;
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::AcpAdapter;
use super::map::{is_hook_tool, map_session_update_with_state};
use crate::question::{parse_numbered_question_text, parse_structured_questions};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::DriverEvent;

struct PendingAsk {
    raw_questions: Option<Vec<Value>>,
    text: String,
}

pub(super) struct ActivePrompt {
    rpc: Arc<JsonRpcClient>,
    session_id: String,
    events: mpsc::UnboundedSender<DriverEvent>,
    pending_asks: HashMap<String, PendingAsk>,
    ignored_hooks: HashSet<String>,
    started_tools: HashSet<String>,
    completed_tools: HashSet<String>,
    error_frame: Option<ErrorPayload>,
}

impl ActivePrompt {
    pub(super) fn new(
        rpc: Arc<JsonRpcClient>,
        session_id: String,
        events: mpsc::UnboundedSender<DriverEvent>,
    ) -> Self {
        Self {
            rpc,
            session_id,
            events,
            pending_asks: HashMap::new(),
            ignored_hooks: HashSet::new(),
            started_tools: HashSet::new(),
            completed_tools: HashSet::new(),
            error_frame: None,
        }
    }

    pub(super) fn owns(&self, rpc: &Arc<JsonRpcClient>, params: &Value) -> bool {
        Arc::ptr_eq(&self.rpc, rpc)
            && params.get("sessionId").and_then(Value::as_str) == Some(self.session_id.as_str())
    }

    pub(super) fn connection_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    pub(super) async fn update(&mut self, adapter: &dyn AcpAdapter, params: &Value) {
        let Some(update) = params.get("update") else {
            return;
        };
        let mut already_started = true;
        let call_id = update.get("toolCallId").and_then(Value::as_str);
        match (update.get("sessionUpdate").and_then(Value::as_str), call_id) {
            (Some("tool_call"), Some(id)) => {
                if self.completed_tools.contains(id) {
                    return;
                }
                if is_hook_tool(update) {
                    self.ignored_hooks.insert(id.to_owned());
                    return;
                }
                let first = self.started_tools.insert(id.to_owned());
                if is_ask_question_tool(update) {
                    let raw_questions = update
                        .get("rawInput")
                        .and_then(|r| r.get("questions"))
                        .and_then(Value::as_array)
                        .cloned();
                    self.pending_asks
                        .entry(id.to_owned())
                        .and_modify(|ask| {
                            if ask.raw_questions.is_none() {
                                ask.raw_questions = raw_questions.clone();
                            }
                        })
                        .or_insert(PendingAsk {
                            raw_questions,
                            text: String::new(),
                        });
                } else if first {
                    // 只认首次 tool_call，终态回填的 ToolStarted 不代表刚启动。
                    self.rpc.observe_tool_start().await;
                }
                // 同一 toolCallId 重复下发 tool_call（如参数刷新）不重复发 ToolStarted 卡片。
                if !first {
                    return;
                }
            }
            (Some("tool_call_update"), id)
                if matches!(
                    update.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "cancelled" | "error")
                ) =>
            {
                if let Some(id) = id
                    && (!self.completed_tools.insert(id.to_owned())
                        || self.ignored_hooks.remove(id))
                {
                    return;
                }
                already_started = id.is_some_and(|id| self.started_tools.remove(id));
                if let Some(id) = id {
                    self.pending_asks.remove(id);
                }
            }
            _ => {}
        }
        for event in map_session_update_with_state(params, already_started) {
            self.forward(adapter, event);
        }
    }

    pub(super) fn flush_error_frame(&mut self) {
        if let Some(frame) = self.error_frame.take() {
            let _ = self
                .events
                .send(DriverEvent::TextDelta { text: frame.detail });
        }
    }

    pub(super) fn discard_error_frame(&mut self) {
        self.error_frame = None;
    }

    pub(super) fn take_error_frame(self) -> Option<ErrorPayload> {
        self.error_frame
    }

    fn forward(&mut self, adapter: &dyn AcpAdapter, event: DriverEvent) {
        // 只暂存厂商异常格式的候选尾帧。后续仍有正文或工具活动时，按原顺序还原。
        if matches!(
            event,
            DriverEvent::TextDelta { .. }
                | DriverEvent::ThinkingDelta { .. }
                | DriverEvent::ToolStarted { .. }
                | DriverEvent::ToolFinished { .. }
        ) {
            self.flush_error_frame();
        }
        if let DriverEvent::TextDelta { ref text } = event {
            for ask in self.pending_asks.values_mut() {
                ask.text.push_str(text);
            }
            if let Some(code) = adapter.terminal_error(text) {
                self.error_frame = Some(ErrorPayload::new(code, text));
                return;
            }
        }
        let _ = self.events.send(event);
    }

    /// 只在正常收尾时把未结束的提问工具转成异步提问，失败或取消不产生待办。
    pub(super) fn finish(self) -> Option<ErrorPayload> {
        if self.error_frame.is_some() {
            return self.error_frame;
        }
        for ask in self.pending_asks.into_values() {
            let parsed = ask
                .raw_questions
                .as_deref()
                .and_then(parse_structured_questions)
                .or_else(|| parse_numbered_question_text(&ask.text));
            if let Some(q) = parsed {
                let _ = self.events.send(DriverEvent::QuestionRequested {
                    question_id: Uuid::new_v4().to_string(),
                    items: q.items,
                    deferred: true,
                });
            }
        }
        None
    }
}

fn is_ask_question_tool(update: &Value) -> bool {
    for key in ["title", "name", "kind"] {
        if let Some(val) = update.get(key).and_then(Value::as_str) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("ask_question")
                || lower.contains("askquestion")
                || lower.contains("askuserquestion")
            {
                return true;
            }
        }
    }
    update
        .get("rawInput")
        .and_then(|r| r.get("questions"))
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;
    use mesh_protocol::{ProviderInfo, ProviderKind};
    use serde_json::json;

    use super::*;
    use crate::acp::models::AcpModel;
    use crate::session_kit::unavailable_provider_info;
    use crate::stdio::ndjson::NdjsonChannel;
    use crate::traits::ProviderError;

    struct DummyAdapter;

    #[async_trait]
    impl AcpAdapter for DummyAdapter {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Cursor
        }
        async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
            (
                unavailable_provider_info(ProviderKind::Cursor, "Dummy", "ACP"),
                Vec::new(),
            )
        }
        fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
            Err(ProviderError::Unavailable("dummy".into()))
        }
    }

    #[tokio::test]
    async fn deduplicates_repeated_tool_call_notifications_for_same_id() {
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
        let (rpc, _inbound_rx) = JsonRpcClient::new(ch, raw_rx);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut prompt = ActivePrompt::new(Arc::new(rpc), "s1".into(), tx);
        let call = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "kind": "execute",
                "title": "cargo test"
            }
        });
        prompt.update(&DummyAdapter, &call).await;
        prompt.update(&DummyAdapter, &call).await;
        let first = rx.try_recv().ok();
        let second = rx.try_recv().ok();
        assert!(matches!(
            first,
            Some(DriverEvent::ToolStarted { call_id, .. }) if call_id == "call-1"
        ));
        assert!(second.is_none());
    }

    #[tokio::test]
    async fn duplicate_terminal_update_cannot_flush_error_or_resurrect_tool() {
        let (io, _peer) = tokio::io::duplex(1024);
        let (r, w) = tokio::io::split(io);
        let (ch, raw) = NdjsonChannel::from_streams(w, r);
        let (rpc, _inbound) = JsonRpcClient::new(ch, raw);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut prompt = ActivePrompt::new(Arc::new(rpc), "s1".into(), tx);
        let done = json!({"update":{"sessionUpdate":"tool_call_update", "toolCallId":"x", "status":"completed"}});
        prompt.update(&DummyAdapter, &done).await;
        assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::ToolFinished { .. })
        ));
        prompt.error_frame = Some(ErrorPayload::new(
            mesh_protocol::ErrorCode::TurnFailed,
            "异常尾帧",
        ));
        prompt.update(&DummyAdapter, &done).await;
        assert!(rx.try_recv().is_err());
        assert_eq!(prompt.finish().expect("应保留错误").detail, "异常尾帧");
    }
}
