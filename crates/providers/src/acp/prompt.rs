//! 单轮 ACP 入站状态：按 `toolCallId` 聚合增量 `tool_call` / `tool_call_update` / `tool_call_content_chunk`。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::map::{is_forwarded_child_tool_update, map_session_update_with_state};
use crate::json_util::str_field;
use crate::question::{parse_numbered_question_text, parse_structured_questions};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::DriverEvent;

struct PendingAsk {
    raw_questions: Option<Vec<Value>>,
    text: String,
}

#[derive(Default)]
struct ToolCallAcc {
    started_emitted: bool,
    kind: Option<String>,
    title: Option<String>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    locations: Vec<Value>,
    diff_blocks: Vec<Value>,
    content_items: Vec<Value>,
    text_chunks: String,
}

impl ToolCallAcc {
    fn absorb_update(&mut self, update: &Value) {
        if let Some(k) = str_field(update, "kind").filter(|s| !s.is_empty()) {
            self.kind = Some(k.to_owned());
        }
        if let Some(t) = str_field(update, "title")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.title = Some(t.to_owned());
        }
        if let Some(inp) = update
            .get("rawInput")
            .filter(|v| !v.is_null() && *v != &json!({}))
        {
            self.raw_input = Some(inp.clone());
        }
        if let Some(out) = update.get("rawOutput").filter(|v| !v.is_null()) {
            match (&mut self.raw_output, out.as_object()) {
                (Some(Value::Object(dst)), Some(src)) => {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                _ => self.raw_output = Some(out.clone()),
            }
        }
        if let Some(locs) = update.get("locations").and_then(Value::as_array) {
            for loc in locs {
                if !self.locations.contains(loc) {
                    self.locations.push(loc.clone());
                }
            }
        }
        if let Some(items) = update.get("content").and_then(Value::as_array) {
            let mut new_diffs = Vec::new();
            let mut new_texts = Vec::new();
            for item in items {
                if is_diff_item(item) {
                    new_diffs.push(unwrap_diff_item(item));
                } else {
                    new_texts.push(item.clone());
                }
            }
            if !new_diffs.is_empty() {
                let updated_paths: HashSet<&str> = new_diffs
                    .iter()
                    .filter_map(|d| str_field(d, "path"))
                    .collect();
                self.diff_blocks.retain(|prev| {
                    str_field(prev, "path").is_none_or(|p| !updated_paths.contains(p))
                });
                self.diff_blocks.extend(new_diffs);
            }
            if !new_texts.is_empty() {
                self.content_items = new_texts;
            }
        }
    }

    fn absorb_chunk(&mut self, update: &Value) {
        let Some(chunk) = update
            .get("content")
            .or_else(|| update.get("chunk"))
            .or_else(|| update.get("delta"))
        else {
            return;
        };
        if let Some(arr) = chunk.as_array() {
            for item in arr {
                self.push_chunk_value(item);
            }
        } else {
            self.push_chunk_value(chunk);
        }
    }

    fn push_chunk_value(&mut self, val: &Value) {
        if is_diff_item(val) {
            let diff = unwrap_diff_item(val);
            if !self.diff_blocks.contains(&diff) {
                self.diff_blocks.push(diff);
            }
        } else if let Some(text) = val
            .as_str()
            .or_else(|| str_field(val, "text"))
            .or_else(|| val.get("content").and_then(|c| str_field(c, "text")))
        {
            self.text_chunks.push_str(text);
        }
    }

    fn build_merged_params(&self, params: &Value, raw_update: &Value) -> Value {
        let mut obj: Map<String, Value> = raw_update.as_object().cloned().unwrap_or_default();
        if let Some(ref k) = self.kind {
            obj.insert("kind".into(), Value::String(k.clone()));
        }
        if let Some(ref t) = self.title {
            obj.insert("title".into(), Value::String(t.clone()));
        }
        if let Some(ref inp) = self.raw_input {
            obj.insert("rawInput".into(), inp.clone());
        }
        if let Some(ref out) = self.raw_output {
            obj.insert("rawOutput".into(), out.clone());
        }
        if !self.locations.is_empty() {
            obj.insert("locations".into(), Value::Array(self.locations.clone()));
        }
        let mut content = self.diff_blocks.clone();
        content.extend(self.content_items.iter().cloned());
        if !self.text_chunks.trim().is_empty() && self.content_items.is_empty() {
            content.push(json!({ "type": "text", "text": self.text_chunks }));
        }
        if !content.is_empty() {
            obj.insert("content".into(), Value::Array(content));
        }
        let mut root = params.as_object().cloned().unwrap_or_default();
        root.insert("update".into(), Value::Object(obj));
        Value::Object(root)
    }
}

fn is_diff_item(item: &Value) -> bool {
    str_field(item, "type") == Some("diff")
        || item
            .get("content")
            .is_some_and(|inner| str_field(inner, "type") == Some("diff"))
}

fn unwrap_diff_item(item: &Value) -> Value {
    if str_field(item, "type") == Some("diff") {
        item.clone()
    } else {
        item.get("content").cloned().unwrap_or_else(|| item.clone())
    }
}

pub(super) struct ActivePrompt {
    rpc: Arc<JsonRpcClient>,
    session_id: String,
    events: mpsc::UnboundedSender<DriverEvent>,
    pending_asks: HashMap<String, PendingAsk>,
    tools: HashMap<String, ToolCallAcc>,
    completed_tools: HashSet<String>,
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
            tools: HashMap::new(),
            completed_tools: HashSet::new(),
        }
    }

    pub(super) fn owns(&self, rpc: &Arc<JsonRpcClient>, params: &Value) -> bool {
        Arc::ptr_eq(&self.rpc, rpc)
            && str_field(params, "sessionId") == Some(self.session_id.as_str())
    }

    pub(super) fn connection_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    pub(super) async fn stderr_snapshot(&self) -> String {
        self.rpc.stderr_snapshot().await
    }

    pub(super) async fn update(&mut self, params: &Value) {
        if is_forwarded_child_tool_update(params) {
            return;
        }
        let Some(update) = params.get("update") else {
            return;
        };
        let session_update = str_field(update, "sessionUpdate");
        let call_id = str_field(update, "toolCallId");
        match (session_update, call_id) {
            (Some("tool_call"), Some(id)) => {
                if self.completed_tools.contains(id) {
                    return;
                }
                let acc = self.tools.entry(id.to_owned()).or_default();
                acc.absorb_update(update);
                let first = !acc.started_emitted;
                acc.started_emitted = true;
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
                if !first {
                    return;
                }
                let merged = acc.build_merged_params(params, update);
                for event in map_session_update_with_state(&merged, true) {
                    self.forward(event);
                }
                return;
            }
            (Some("tool_call_content_chunk"), Some(id)) => {
                if !self.completed_tools.contains(id) {
                    self.tools
                        .entry(id.to_owned())
                        .or_default()
                        .absorb_chunk(update);
                }
                return;
            }
            (Some("tool_call_update"), id) => {
                let terminal = matches!(
                    str_field(update, "status"),
                    Some("completed" | "failed" | "cancelled" | "error")
                );
                if !terminal {
                    if let Some(id) = id
                        && !self.completed_tools.contains(id)
                    {
                        self.tools
                            .entry(id.to_owned())
                            .or_default()
                            .absorb_update(update);
                    }
                    return;
                }
                if let Some(id) = id
                    && !self.completed_tools.insert(id.to_owned())
                {
                    return;
                }
                let mut acc = id.and_then(|id| self.tools.remove(id)).unwrap_or_default();
                let already_started = acc.started_emitted;
                acc.absorb_update(update);
                if let Some(id) = id {
                    self.pending_asks.remove(id);
                }
                let merged = acc.build_merged_params(params, update);
                for event in map_session_update_with_state(&merged, already_started) {
                    self.forward(event);
                }
                return;
            }
            _ => {}
        }
        for event in map_session_update_with_state(params, true) {
            self.forward(event);
        }
    }

    fn forward(&mut self, event: DriverEvent) {
        if let DriverEvent::TextDelta { ref text } = event {
            for ask in self.pending_asks.values_mut() {
                ask.text.push_str(text);
            }
        }
        let _ = self.events.send(event);
    }

    /// 只在正常收尾时把未结束的提问工具转成异步提问，失败或取消不产生待办。
    pub(super) fn finish(self) {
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
    use serde_json::json;

    use super::*;
    use crate::test_support::duplex_rpc;

    #[tokio::test]
    async fn deduplicates_repeated_tool_call_notifications_for_same_id() {
        let (rpc, _inbound_rx, _peer) = duplex_rpc(1024);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);
        let call = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "kind": "execute",
                "title": "cargo test"
            }
        });
        prompt.update(&call).await;
        prompt.update(&call).await;
        let first = rx.try_recv().ok();
        let second = rx.try_recv().ok();
        assert!(matches!(
            first,
            Some(DriverEvent::ToolStarted { call_id, .. }) if call_id == "call-1"
        ));
        assert!(second.is_none());
    }

    #[tokio::test]
    async fn duplicate_terminal_update_cannot_resurrect_tool() {
        let (rpc, _inbound, _peer) = duplex_rpc(1024);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);
        let done = json!({"update":{"sessionUpdate":"tool_call_update", "toolCallId":"x", "status":"completed"}});
        prompt.update(&done).await;
        assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::ToolFinished { .. })
        ));
        prompt.update(&done).await;
        assert!(rx.try_recv().is_err());
        prompt.finish();
    }

    #[tokio::test]
    async fn aggregates_incremental_tool_call_diff_locations_title_and_chunks() {
        let (rpc, _inbound, _peer) = duplex_rpc(1024);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);

        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "edit-1",
                    "kind": "edit",
                    "locations": [{ "path": "src/lib.rs" }],
                    "content": [{
                        "type": "diff",
                        "path": "src/lib.rs",
                        "oldText": "let a = 1;\n",
                        "newText": "let a = 2;\n"
                    }]
                }
            }))
            .await;
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "edit-1",
                    "status": "in_progress",
                    "title": "Edit src/lib.rs"
                }
            }))
            .await;
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "edit-1",
                    "status": "completed",
                    "rawOutput": { "exitCode": 0 }
                }
            }))
            .await;

        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::ToolStarted { call_id, input_summary, .. })
                if call_id == "edit-1" && input_summary == "src/lib.rs"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::ToolFinished { call_id, ok: true, output_summary, input_summary })
                if call_id == "edit-1"
                    && input_summary.as_deref() == Some("Edit src/lib.rs")
                    && output_summary.contains("-let a = 1;\n+let a = 2;")
        ));

        // 流式 tool_call_content_chunk 同样在终态聚合保留。
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "cmd-1",
                    "kind": "execute",
                    "title": "cargo check"
                }
            }))
            .await;
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_content_chunk",
                    "toolCallId": "cmd-1",
                    "content": { "type": "text", "text": "Checking mesh-providers\n" }
                }
            }))
            .await;
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_content_chunk",
                    "toolCallId": "cmd-1",
                    "content": { "type": "text", "text": "Finished dev" }
                }
            }))
            .await;
        prompt
            .update(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "cmd-1",
                    "status": "completed"
                }
            }))
            .await;
        let _ = rx.try_recv();
        assert!(matches!(
            rx.try_recv(),
            Ok(DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. })
                if call_id == "cmd-1" && output_summary == "Checking mesh-providers\nFinished dev"
        ));
    }
}
