//! ACP 单次工具调用增量聚合器（`ToolCallAcc`）：预算受控合并 `rawInput` / `rawOutput` / `locations` / `diff` / 流式文本。

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use crate::json_util::{estimate_json_bytes, str_field};
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;

/// 单轮 ACP 工具/位置/diff 累积条目上限与总字节预算（对齐 Codex `MAX_TRACKED_ITEMS = 512`）。
pub(super) const MAX_TRACKED_ITEMS: usize = 512;
pub(super) const MAX_TOOL_ACC_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct ToolCallAcc {
    pub(super) preview: Option<String>,
    pub(super) started_emitted: bool,
    kind: Option<String>,
    name: Option<String>,
    pub(super) meta: Option<Value>,
    title: Option<String>,
    pub(super) raw_input: Option<Value>,
    raw_output: Option<Value>,
    pub(super) locations: Vec<Value>,
    pub(super) location_keys: HashSet<String>,
    pub(super) diff_blocks: Vec<Value>,
    pub(super) acc_bytes: usize,
    content_items: Vec<Value>,
    /// 记录当前 `content_items` 是否来自终态 `tool_call_update`，防止前置占位文本吞掉后续流式 chunk。
    content_from_terminal_update: bool,
    pub(super) text_chunks: String,
    pub(super) text_chunk_chars: usize,
    pub(super) text_chunks_truncated: bool,
}

impl ToolCallAcc {
    #[cfg(test)]
    pub(super) fn absorb_update(&mut self, update: &Value) {
        self.absorb_update_with_terminal(update, is_terminal_status(update));
    }

    pub(super) fn absorb_update_with_terminal(&mut self, update: &Value, is_terminal: bool) {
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

    pub(super) fn absorb_chunk(&mut self, update: &Value) {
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

    pub(super) fn upsert_diff(&mut self, diff: Value) {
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

    /// 零分配 `O(1)` 判定是否为提问工具，避免非终态更新深拷贝整个 `ToolCallAcc`。
    pub(super) fn is_ask_question(&self) -> bool {
        let matches_name = [&self.title, &self.name, &self.kind]
            .into_iter()
            .any(|opt| {
                opt.as_deref().is_some_and(|val| {
                    ["ask_question", "askquestion", "askuserquestion"]
                        .iter()
                        .any(|m| contains_ascii_ignore_case(val, m))
                })
            });
        matches_name || self.raw_questions().is_some_and(|arr| !arr.is_empty())
    }

    /// 零分配读取已累计的 `rawInput.questions` 切片。
    pub(super) fn raw_questions(&self) -> Option<&[Value]> {
        self.raw_input
            .as_ref()?
            .get("questions")?
            .as_array()
            .map(Vec::as_slice)
    }

    pub(super) fn build_merged_update(&self, raw_update: &Value) -> Value {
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
}

/// 按值接管已构造好的 `merged_update`，避免在 `tool_call` 路径二次构建并深拷贝 `ToolCallAcc`。
pub(super) fn build_merged_params(params: &Value, merged_update: Value) -> Value {
    let mut root = params.as_object().cloned().unwrap_or_default();
    root.insert("update".into(), merged_update);
    Value::Object(root)
}

pub(super) fn is_terminal_status(update: &Value) -> bool {
    matches!(
        str_field(update, "status"),
        Some("completed" | "failed" | "cancelled" | "error")
    )
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    !n.is_empty()
        && haystack.len() >= n.len()
        && haystack
            .as_bytes()
            .windows(n.len())
            .any(|w| w.eq_ignore_ascii_case(n))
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
