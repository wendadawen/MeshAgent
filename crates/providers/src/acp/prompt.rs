//! 单轮 ACP 入站状态。原生会话、连接、工具引用与待确认的错误帧只在本轮有效。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mesh_protocol::ErrorPayload;
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::AcpAdapter;
use super::map::map_session_update_with_state;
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
                if update
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.starts_with("hook"))
                {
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
                    self.pending_asks.insert(
                        id.to_owned(),
                        PendingAsk {
                            raw_questions,
                            text: String::new(),
                        },
                    );
                } else if first {
                    // 只认首次 tool_call，终态回填的 ToolStarted 不代表刚启动。
                    self.rpc.observe_tool_start().await;
                }
            }
            (Some("tool_call_update"), id)
                if matches!(
                    update.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "cancelled" | "error")
                ) =>
            {
                if id.is_some_and(|id| self.ignored_hooks.remove(id)) {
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
                    prompt: q.prompt,
                    options: q.options,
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
