//! 单轮 ACP 入站状态：按 `toolCallId` 聚合增量 `tool_call` / `tool_call_update` / `tool_call_content_chunk`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::map::{is_forwarded_child_tool_update, map_session_update_with_state, map_tool_update};
use crate::json_util::{normalize_tool_id, str_field};
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;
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
    name: Option<String>,
    meta: Option<Value>,
    title: Option<String>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    locations: Vec<Value>,
    diff_blocks: Vec<Value>,
    content_items: Vec<Value>,
    /// 记录当前 `content_items` 是否来自终态 `tool_call_update`，防止前置占位文本吞掉后续流式 chunk。
    content_from_terminal_update: bool,
    text_chunks: String,
    text_chunk_chars: usize,
    text_chunks_truncated: bool,
}

impl ToolCallAcc {
    #[cfg(test)]
    fn absorb_update(&mut self, update: &Value) {
        self.absorb_update_with_terminal(update, is_terminal_status(update));
    }

    fn absorb_update_with_terminal(&mut self, update: &Value, is_terminal: bool) {
        if let Some(k) = str_field(update, "kind").filter(|s| !s.is_empty()) {
            self.kind = Some(k.to_owned());
        }
        if let Some(n) = str_field(update, "name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.name = Some(n.to_owned());
        }
        if let Some(m) = update.get("_meta").filter(|v| !v.is_null()) {
            match (&mut self.meta, m.as_object()) {
                (Some(Value::Object(dst)), Some(src)) => {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                _ => self.meta = Some(m.clone()),
            }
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
            let mut new_texts = Vec::new();
            for item in items {
                if is_diff_item(item) {
                    self.upsert_diff(unwrap_diff_item(item));
                } else {
                    new_texts.push(item.clone());
                }
            }
            if !new_texts.is_empty() {
                let incoming_has_text = new_texts.iter().any(content_item_has_text);
                let existing_has_text = self.content_items.iter().any(content_item_has_text);
                if incoming_has_text || !existing_has_text {
                    self.content_items = new_texts;
                    if incoming_has_text && is_terminal {
                        self.content_from_terminal_update = true;
                    }
                }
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

    fn upsert_diff(&mut self, diff: Value) {
        if let Some(path) = str_field(&diff, "path") {
            self.diff_blocks
                .retain(|prev| str_field(prev, "path") != Some(path));
        } else if self.diff_blocks.contains(&diff) {
            return;
        }
        self.diff_blocks.push(diff);
    }

    fn push_chunk_value(&mut self, val: &Value) {
        if is_diff_item(val) {
            self.upsert_diff(unwrap_diff_item(val));
        } else if let Some(text) = val
            .as_str()
            .or_else(|| str_field(val, "text"))
            .or_else(|| val.get("content").and_then(|c| str_field(c, "text")))
        {
            self.push_text_chunk(text);
        }
    }

    fn push_text_chunk(&mut self, text: &str) {
        if self.text_chunks_truncated || text.is_empty() {
            return;
        }
        for ch in text.chars() {
            if self.text_chunk_chars >= TOOL_PAYLOAD_GUARD_CHARS {
                self.text_chunks.push('…');
                self.text_chunks_truncated = true;
                break;
            }
            self.text_chunks.push(ch);
            self.text_chunk_chars += 1;
        }
    }

    fn build_merged_update(&self, raw_update: &Value) -> Value {
        let mut obj: Map<String, Value> = raw_update.as_object().cloned().unwrap_or_default();
        if let Some(ref k) = self.kind {
            obj.insert("kind".into(), Value::String(k.clone()));
        }
        if let Some(ref n) = self.name {
            obj.insert("name".into(), Value::String(n.clone()));
        }
        if let Some(ref m) = self.meta {
            obj.insert("_meta".into(), m.clone());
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
        // 已累计流式 chunk 时，仅当终态文本完整包含已流式文本（或非短占位文本）才允许替换，避免 `"done"` 吞掉 stdout。
        let has_chunk_text = !self.text_chunks.trim().is_empty();
        let terminal_covers_chunks = self.content_from_terminal_update
            && crate::json_util::join_content_text(self.content_items.iter().filter_map(|item| {
                item.get("content")
                    .and_then(|inner| str_field(inner, "text"))
                    .or_else(|| str_field(item, "text"))
                    .map(str::trim)
            }))
            .is_some_and(|term| term.contains(self.text_chunks.trim()));
        if has_chunk_text && !terminal_covers_chunks {
            content.push(json!({ "type": "text", "text": self.text_chunks }));
        } else {
            content.extend(self.content_items.iter().cloned());
        }
        if !content.is_empty() {
            obj.insert("content".into(), Value::Array(content));
        }
        Value::Object(obj)
    }

    fn build_merged_params(&self, params: &Value, raw_update: &Value) -> Value {
        let mut root = params.as_object().cloned().unwrap_or_default();
        root.insert("update".into(), self.build_merged_update(raw_update));
        Value::Object(root)
    }
}

fn content_item_has_text(item: &Value) -> bool {
    item.get("content")
        .and_then(|inner| str_field(inner, "text"))
        .or_else(|| str_field(item, "text"))
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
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
    next_anon_id: u64,
    anon_started: VecDeque<String>,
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
            next_anon_id: 0,
            anon_started: VecDeque::new(),
        }
    }

    fn resolve_start_id(&mut self, update: &Value) -> String {
        normalize_tool_id(update.get("toolCallId")).unwrap_or_else(|| {
            self.next_anon_id = self.next_anon_id.saturating_add(1);
            let id = format!("acp-tool-{}", self.next_anon_id);
            self.anon_started.push_back(id.clone());
            id
        })
    }

    fn resolve_update_id(&mut self, update: &Value, terminal: bool) -> Option<String> {
        normalize_tool_id(update.get("toolCallId")).or_else(|| {
            if terminal {
                self.anon_started.pop_front()
            } else {
                self.anon_started.front().cloned()
            }
        })
    }

    fn with_call_id(value: &Value, id: &str) -> Value {
        let mut obj = value.as_object().cloned().unwrap_or_default();
        obj.insert("toolCallId".into(), Value::String(id.to_owned()));
        Value::Object(obj)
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
        match session_update {
            Some("tool_call") => {
                let id = self.resolve_start_id(update);
                if self.completed_tools.contains(&id) {
                    return;
                }
                let tagged_update = Self::with_call_id(update, &id);
                let terminal = is_terminal_status(&tagged_update);
                let (first, merged_update, merged) = {
                    let acc = self.tools.entry(id.clone()).or_default();
                    acc.absorb_update_with_terminal(&tagged_update, terminal);
                    let first = !acc.started_emitted;
                    acc.started_emitted = true;
                    (
                        first,
                        acc.build_merged_update(&tagged_update),
                        acc.build_merged_params(params, &tagged_update),
                    )
                };
                if first && !is_ask_question_tool(&merged_update) {
                    // 只认首次 tool_call，终态回填的 ToolStarted 不代表刚启动。
                    self.rpc.observe_tool_start().await;
                }
                if first {
                    for event in map_session_update_with_state(&merged, true) {
                        self.forward(event);
                    }
                }
                if terminal {
                    self.completed_tools.insert(id.clone());
                    self.tools.remove(&id);
                    self.pending_asks.remove(&id);
                    self.anon_started.retain(|x| x != &id);
                    for event in map_tool_update(&merged_update, true) {
                        self.forward(event);
                    }
                } else if is_ask_question_tool(&merged_update) {
                    self.record_pending_ask(&id, &merged_update);
                }
                return;
            }
            Some("tool_call_content_chunk") => {
                let Some(id) = self.resolve_update_id(update, false) else {
                    return;
                };
                if !self.completed_tools.contains(&id) {
                    self.tools.entry(id).or_default().absorb_chunk(update);
                }
                return;
            }
            Some("tool_call_update") => {
                let terminal = is_terminal_status(update);
                let Some(id) = self.resolve_update_id(update, terminal) else {
                    return;
                };
                let tagged_update = Self::with_call_id(update, &id);
                if !terminal {
                    if !self.completed_tools.contains(&id) {
                        let merged_update = {
                            let acc = self.tools.entry(id.clone()).or_default();
                            acc.absorb_update_with_terminal(&tagged_update, false);
                            acc.build_merged_update(&tagged_update)
                        };
                        if is_ask_question_tool(&merged_update) {
                            self.record_pending_ask(&id, &merged_update);
                        }
                    }
                    return;
                }
                if !self.completed_tools.insert(id.clone()) {
                    return;
                }
                let mut acc = self.tools.remove(&id).unwrap_or_default();
                let already_started = acc.started_emitted;
                acc.absorb_update_with_terminal(&tagged_update, true);
                self.pending_asks.remove(&id);
                let merged = acc.build_merged_params(params, &tagged_update);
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

    fn record_pending_ask(&mut self, id: &str, update: &Value) {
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

fn is_terminal_status(update: &Value) -> bool {
    matches!(
        str_field(update, "status"),
        Some("completed" | "failed" | "cancelled" | "error")
    )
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
#[path = "prompt_tests.rs"]
mod tests;
