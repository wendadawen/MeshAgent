//! 单轮 ACP 入站状态：按 `toolCallId` 聚合增量 `tool_call` / `tool_call_update` / `tool_call_content_chunk`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::map::{is_forwarded_child_tool_update, map_session_update_with_state, map_tool_update};
use crate::json_util::{estimate_json_bytes, normalize_tool_id, str_field};
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;
use crate::question::{parse_numbered_question_text, parse_structured_questions};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::DriverEvent;

/// 单轮 ACP 工具/位置/diff 累积条目上限与总字节预算（对齐 Codex `MAX_TRACKED_ITEMS = 512`）。
const MAX_TRACKED_ITEMS: usize = 512;
const MAX_TOOL_ACC_BYTES: usize = 4 * 1024 * 1024;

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
    location_keys: HashSet<String>,
    diff_blocks: Vec<Value>,
    acc_bytes: usize,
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
        for (k, slot, trim) in [
            ("kind", &mut self.kind, false),
            ("name", &mut self.name, true),
            ("title", &mut self.title, true),
        ] {
            let val = str_field(update, k)
                .map(|s| if trim { s.trim() } else { s })
                .filter(|s| !s.is_empty());
            if let Some(s) = val {
                *slot = Some(s.to_owned());
            }
        }
        if let Some(m) = update.get("_meta").filter(|v| !v.is_null()) {
            merge_budgeted_value(&mut self.meta, m, &mut self.acc_bytes);
        }
        if let Some(inp) = update
            .get("rawInput")
            .filter(|v| !v.is_null() && *v != &json!({}))
        {
            replace_budgeted_value(&mut self.raw_input, inp, &mut self.acc_bytes);
        }
        if let Some(out) = update.get("rawOutput").filter(|v| !v.is_null()) {
            merge_budgeted_value(&mut self.raw_output, out, &mut self.acc_bytes);
        }
        if let Some(locs) = update.get("locations").and_then(Value::as_array) {
            for loc in locs {
                if self.locations.len() >= MAX_TRACKED_ITEMS {
                    break;
                }
                let Ok(key) = serde_json::to_string(loc) else {
                    continue;
                };
                if self.location_keys.contains(&key) {
                    continue;
                }
                let loc_bytes = estimate_json_bytes(loc).saturating_add(key.len());
                if self.acc_bytes.saturating_add(loc_bytes) > MAX_TOOL_ACC_BYTES {
                    break;
                }
                if self.location_keys.insert(key) {
                    self.acc_bytes = self.acc_bytes.saturating_add(loc_bytes);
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
                    let sum = |xs: &[Value]| {
                        xs.iter()
                            .map(estimate_json_bytes)
                            .fold(0usize, usize::saturating_add)
                    };
                    let total = self
                        .acc_bytes
                        .saturating_sub(sum(&self.content_items))
                        .saturating_add(sum(&new_texts));
                    if new_texts.len() <= MAX_TRACKED_ITEMS && total <= MAX_TOOL_ACC_BYTES {
                        self.acc_bytes = total;
                        self.content_items = new_texts;
                        if incoming_has_text && is_terminal {
                            self.content_from_terminal_update = true;
                        }
                    }
                }
            }
        }
    }

    fn absorb_chunk(&mut self, update: &Value) {
        let Some(chunk) = ["content", "chunk", "delta"]
            .into_iter()
            .find_map(|k| update.get(k))
        else {
            return;
        };
        let items = chunk
            .as_array()
            .map_or(std::slice::from_ref(chunk), Vec::as_slice);
        for val in items {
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
    }

    fn upsert_diff(&mut self, diff: Value) {
        let path = str_field(&diff, "path");
        if path.is_none() && self.diff_blocks.contains(&diff) {
            return;
        }
        let (removed_bytes, removed_count) = path.map_or((0, 0), |p| {
            self.diff_blocks
                .iter()
                .filter(|prev| str_field(prev, "path") == Some(p))
                .fold((0usize, 0usize), |(b, c), prev| {
                    (b.saturating_add(estimate_json_bytes(prev)), c + 1)
                })
        });
        let next_bytes = self
            .acc_bytes
            .saturating_sub(removed_bytes)
            .saturating_add(estimate_json_bytes(&diff));
        let next_count = self.diff_blocks.len().saturating_sub(removed_count) + 1;
        if next_count > MAX_TRACKED_ITEMS || next_bytes > MAX_TOOL_ACC_BYTES {
            return;
        }
        if let Some(p) = path {
            self.diff_blocks
                .retain(|prev| str_field(prev, "path") != Some(p));
        }
        self.acc_bytes = next_bytes;
        self.diff_blocks.push(diff);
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
        let strs = [
            ("kind", &self.kind),
            ("name", &self.name),
            ("title", &self.title),
        ];
        for (k, v) in strs {
            if let Some(s) = v {
                obj.insert(k.into(), Value::String(s.clone()));
            }
        }
        let vals = [
            ("_meta", &self.meta),
            ("rawInput", &self.raw_input),
            ("rawOutput", &self.raw_output),
        ];
        for (k, v) in vals {
            if let Some(val) = v {
                obj.insert(k.into(), val.clone());
            }
        }
        if !self.locations.is_empty() {
            obj.insert("locations".into(), Value::Array(self.locations.clone()));
        }
        let mut content = self.diff_blocks.clone();
        // 已累计流式 chunk 时，仅当终态文本完整包含已流式文本（或非短占位文本）才允许替换，避免 `"done"` 吞掉 stdout。
        let has_chunk_text = !self.text_chunks.trim().is_empty();
        let terminal_covers_chunks = self.content_from_terminal_update
            && crate::json_util::join_content_text(
                self.content_items.iter().filter_map(content_item_text),
            )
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

fn content_item_text(item: &Value) -> Option<&str> {
    item.get("content")
        .and_then(|inner| str_field(inner, "text"))
        .or_else(|| str_field(item, "text"))
        .map(str::trim)
}

fn content_item_has_text(item: &Value) -> bool {
    content_item_text(item).is_some_and(|s| !s.is_empty())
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

fn replace_budgeted_value(slot: &mut Option<Value>, next: &Value, acc_bytes: &mut usize) {
    let prev_bytes = slot.as_ref().map_or(0, estimate_json_bytes);
    let next_bytes = estimate_json_bytes(next);
    let total = acc_bytes
        .saturating_sub(prev_bytes)
        .saturating_add(next_bytes);
    if total <= MAX_TOOL_ACC_BYTES {
        *acc_bytes = total;
        *slot = Some(next.clone());
    }
}

fn merge_budgeted_value(slot: &mut Option<Value>, next: &Value, acc_bytes: &mut usize) {
    if let (Some(Value::Object(dst)), Some(src)) = (slot.as_mut(), next.as_object()) {
        for (k, v) in src {
            let entry_overhead = k.len().saturating_add(4);
            let prev = dst.get(k).map_or(0, |old| {
                entry_overhead.saturating_add(estimate_json_bytes(old))
            });
            let add = entry_overhead.saturating_add(estimate_json_bytes(v));
            let total = acc_bytes.saturating_sub(prev).saturating_add(add);
            if total <= MAX_TOOL_ACC_BYTES {
                *acc_bytes = total;
                dst.insert(k.clone(), v.clone());
            }
        }
    } else {
        replace_budgeted_value(slot, next, acc_bytes);
    }
}

#[derive(Default)]
struct BoundedCompletedSet {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl BoundedCompletedSet {
    fn contains(&self, id: &str) -> bool {
        self.set.contains(id)
    }

    fn insert(&mut self, id: String) -> bool {
        if !self.set.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > MAX_TRACKED_ITEMS
            && let Some(evicted) = self.order.pop_front()
        {
            self.set.remove(&evicted);
        }
        true
    }
}

pub(super) struct ActivePrompt {
    rpc: Arc<JsonRpcClient>,
    session_id: String,
    events: mpsc::UnboundedSender<DriverEvent>,
    pending_asks: HashMap<String, PendingAsk>,
    tools: HashMap<String, ToolCallAcc>,
    completed_tools: BoundedCompletedSet,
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
            completed_tools: BoundedCompletedSet::default(),
            next_anon_id: 0,
            anon_started: VecDeque::new(),
        }
    }

    fn admit_start_id(&mut self, update: &Value) -> Option<String> {
        if let Some(id) = normalize_tool_id(update.get("toolCallId")) {
            let blocked = self.completed_tools.contains(&id)
                || (!self.tools.contains_key(&id) && self.tools.len() >= MAX_TRACKED_ITEMS);
            return (!blocked).then_some(id);
        }
        if self.tools.len() >= MAX_TRACKED_ITEMS || self.anon_started.len() >= MAX_TRACKED_ITEMS {
            return None;
        }
        let max_probes = MAX_TRACKED_ITEMS * 2 + 8;
        let id = (0..max_probes).find_map(|_| {
            self.next_anon_id = self.next_anon_id.saturating_add(1);
            let cand = format!("acp-tool-{}", self.next_anon_id);
            (!self.tools.contains_key(&cand) && !self.completed_tools.contains(&cand))
                .then_some(cand)
        })?;
        self.anon_started.push_back(id.clone());
        Some(id)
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
        Arc::ptr_eq(&self.rpc, rpc) && str_field(params, "sessionId") == Some(&self.session_id)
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
                let Some(id) = self.admit_start_id(update) else {
                    return;
                };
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
                if !self.completed_tools.contains(&id)
                    && (self.tools.contains_key(&id) || self.tools.len() < MAX_TRACKED_ITEMS)
                {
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
                    if !self.completed_tools.contains(&id)
                        && (self.tools.contains_key(&id) || self.tools.len() < MAX_TRACKED_ITEMS)
                    {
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
                self.anon_started.retain(|x| x != &id);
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
    let matches_name = ["title", "name", "kind"].into_iter().any(|key| {
        str_field(update, key).is_some_and(|val| {
            let low = val.to_ascii_lowercase();
            ["ask_question", "askquestion", "askuserquestion"]
                .iter()
                .any(|m| low.contains(m))
        })
    });
    matches_name
        || update
            .get("rawInput")
            .and_then(|r| r.get("questions"))
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
}

#[cfg(test)]
#[path = "prompt_tests.rs"]
mod tests;
