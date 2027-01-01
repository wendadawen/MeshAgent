//! 单轮 ACP 入站状态：按 `toolCallId` 聚合增量 `tool_call` / `tool_call_update` / `tool_call_content_chunk`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

#[path = "prompt_acc.rs"]
mod acc;
#[cfg(test)]
use acc::MAX_TOOL_ACC_BYTES;
use acc::{MAX_TRACKED_ITEMS, ToolCallAcc, build_merged_params, is_terminal_status};

use super::map::{is_forwarded_child_tool_update, map_session_update_with_state, map_tool_update};
#[cfg(test)]
use crate::json_util::estimate_json_bytes;
use crate::json_util::{normalize_tool_id, str_field};
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;
use crate::question::{parse_numbered_question_text, parse_structured_questions};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::DriverEvent;

struct PendingAsk {
    raw_questions: Option<Vec<Value>>,
    text: String,
    text_chars: usize,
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
        self.owns_connection(rpc) && str_field(params, "sessionId") == Some(&self.session_id)
    }
    pub(super) fn owns_connection(&self, rpc: &Arc<JsonRpcClient>) -> bool {
        Arc::ptr_eq(&self.rpc, rpc)
    }
    pub(super) fn connection_closed(&self) -> bool {
        self.rpc.is_closed()
    }
    pub(super) async fn stderr_snapshot(&self) -> String {
        self.rpc.stderr_snapshot().await
    }

    pub(super) fn approval_preview(&mut self, id: String, patch: Option<String>) {
        if !self.completed_tools.contains(&id)
            && (self.tools.contains_key(&id) || self.tools.len() < MAX_TRACKED_ITEMS)
        {
            self.tools.entry(id).or_default().preview = patch;
        }
    }

    fn finish_events(&mut self, update: &Value, started: bool, preview: Option<String>) {
        for mut event in map_tool_update(update, started) {
            if let DriverEvent::ToolFinished {
                ok: true,
                output_summary,
                ..
            } = &mut event
                && let Some(patch) = &preview
                && !crate::diff_util::looks_like_unified_diff(output_summary)
                && !update
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|v| v.iter().any(|b| str_field(b, "type") == Some("diff")))
                && !update.get("rawOutput").is_some_and(|o| {
                    o.get("changed") == Some(&Value::Bool(false))
                        || ["diff", "patch"].iter().any(|k| {
                            o.get(k)
                                .is_some_and(|v| v.as_str().is_none_or(|s| s.is_empty()))
                        })
                })
            {
                let tail = crate::process::truncate_chars(
                    output_summary,
                    TOOL_PAYLOAD_GUARD_CHARS.saturating_sub(patch.len() + 12),
                );
                *output_summary = format!("审批预览\n{patch}\n{tail}");
            }
            self.forward(event);
        }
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
                let (first, is_ask, merged_update) = {
                    let acc = self.tools.entry(id.clone()).or_default();
                    acc.absorb_update_with_terminal(&tagged_update, terminal);
                    let first = !acc.started_emitted;
                    acc.started_emitted = true;
                    let is_ask = acc.is_ask_question();
                    let merged_update =
                        (first || terminal).then(|| acc.build_merged_update(&tagged_update));
                    (first, is_ask, merged_update)
                };
                if first && !is_ask {
                    // 只认首次 tool_call，终态回填的 ToolStarted 不代表刚启动。
                    self.rpc.observe_tool_start().await;
                }
                if first {
                    if let Some(u) = merged_update {
                        let merged = build_merged_params(params, u);
                        for event in map_session_update_with_state(&merged, true) {
                            self.forward(event);
                        }
                        if terminal {
                            self.finish_tool_call(&id, merged.get("update"));
                        } else if is_ask {
                            self.record_pending_ask(&id);
                        }
                    }
                } else if terminal {
                    self.finish_tool_call(&id, merged_update.as_ref());
                } else if is_ask {
                    self.record_pending_ask(&id);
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
                        let is_ask = {
                            let acc = self.tools.entry(id.clone()).or_default();
                            acc.absorb_update_with_terminal(&tagged_update, false);
                            acc.is_ask_question()
                        };
                        if is_ask {
                            self.record_pending_ask(&id);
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
                let merged_update = acc.build_merged_update(&tagged_update);
                self.finish_events(&merged_update, already_started, acc.preview);
                return;
            }
            _ => {}
        }
        for event in map_session_update_with_state(params, true) {
            self.forward(event);
        }
    }

    fn finish_tool_call(&mut self, id: &str, update: Option<&Value>) {
        self.completed_tools.insert(id.to_owned());
        let preview = self.tools.remove(id).and_then(|t| t.preview);
        self.pending_asks.remove(id);
        self.anon_started.retain(|x| x != id);
        if let Some(u) = update {
            self.finish_events(u, true, preview);
        }
    }

    fn record_pending_ask(&mut self, id: &str) {
        let needs_questions = self
            .pending_asks
            .get(id)
            .is_none_or(|ask| ask.raw_questions.is_none());
        let raw_questions = needs_questions
            .then(|| {
                self.tools
                    .get(id)
                    .and_then(ToolCallAcc::raw_questions)
                    .map(ToOwned::to_owned)
            })
            .flatten();
        self.pending_asks
            .entry(id.to_owned())
            .and_modify(|ask| {
                if ask.raw_questions.is_none() && raw_questions.is_some() {
                    ask.raw_questions = raw_questions.clone();
                    ask.text.clear();
                    ask.text.shrink_to_fit();
                    ask.text_chars = 0;
                }
            })
            .or_insert(PendingAsk {
                raw_questions,
                text: String::new(),
                text_chars: 0,
            });
    }

    fn forward(&mut self, event: DriverEvent) {
        if let DriverEvent::TextDelta { ref text } = event {
            for ask in self.pending_asks.values_mut() {
                if ask.raw_questions.is_none() && ask.text_chars < TOOL_PAYLOAD_GUARD_CHARS {
                    let room = TOOL_PAYLOAD_GUARD_CHARS - ask.text_chars;
                    for ch in text.chars().take(room) {
                        ask.text.push(ch);
                        ask.text_chars += 1;
                    }
                }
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

#[cfg(test)]
#[path = "prompt_tests.rs"]
mod tests;
