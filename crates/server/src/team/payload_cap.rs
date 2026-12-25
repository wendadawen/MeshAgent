//! 协作 MCP 工具返回 JSON 的总字节上限保护（防撞 `loopback_mcp` 4 MiB 单行响应上限）。

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{Value, json};

use crate::util::{pretty_json_len, truncate_utf8_prefix, truncate_utf8_tail};

/// 工具返回 JSON 美化序列化后的总字节软上限（512 KiB）：
/// 即使外层 `BridgeResponse` 发生最坏情况 JSON 转义膨胀，仍远低于 `loopback_mcp` 的 4 MiB 硬上限。
pub(super) const MAX_TOOL_JSON_BYTES: usize = 512 * 1024;
const MAX_READ_ERROR_BYTES: usize = 4 * 1024;
const MAX_READ_PROMPT_BYTES: usize = 4 * 1024;
const MAX_LIST_TITLE_BYTES: usize = 256;
const MAX_LIST_ERROR_BYTES: usize = 512;
const MAX_LIST_PROMPT_BYTES: usize = 2 * 1024;
/// 超限时单个子项最多保留的最新待决提问条数，避免单个异常子项挤占全部列表配额。
const MAX_LIST_PENDING_QUESTIONS: usize = 8;

#[derive(Serialize)]
struct TruncatedChildrenProbe<'a> {
    children: &'a [&'a Value],
    total_children: usize,
    truncated: bool,
}

fn cap_string_prefix(slot: &mut Value, max_bytes: usize) -> bool {
    let Some(s) = slot.as_str() else {
        return false;
    };
    let (prefix, cut) = truncate_utf8_prefix(s, max_bytes);
    if cut {
        *slot = Value::String(format!("{prefix}…"));
    }
    cut
}

fn cap_string_tail(slot: &mut Value, max_bytes: usize) -> bool {
    let Some(s) = slot.as_str() else {
        return false;
    };
    let (tail, cut) = truncate_utf8_tail(s, max_bytes);
    if cut {
        *slot = Value::String(tail.to_owned());
    }
    cut
}

fn cap_question_prompts(questions: &mut Value, max_prompt_bytes: usize) -> bool {
    let Some(arr) = questions.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for q in arr {
        if let Some(prompt) = q.get_mut("prompt") {
            changed |= cap_string_prefix(prompt, max_prompt_bytes);
        }
    }
    changed
}

/// 将 `mesh_team_read_child` 响应严格收敛在 `max_json_bytes` 内：
/// 优先保核心正文 `text`——超限时依次弹出多余 `pending_questions` → 缩减 `error` → 最后才裁剪 `text` 尾部。
pub(super) fn bound_read_child_payload(mut payload: Value, max_json_bytes: usize) -> Value {
    if pretty_json_len(&payload) <= max_json_bytes {
        return payload;
    }
    let mut trimmed = false;
    if let Some(obj) = payload.as_object_mut() {
        if let Some(err) = obj.get_mut("error") {
            trimmed |= cap_string_prefix(err, MAX_READ_ERROR_BYTES);
        }
        if let Some(qs) = obj.get_mut("pending_questions") {
            trimmed |= cap_question_prompts(qs, MAX_READ_PROMPT_BYTES);
        }
        if trimmed {
            obj.insert("truncated".into(), Value::Bool(true));
        }
    }
    while pretty_json_len(&payload) > max_json_bytes {
        let Some(obj) = payload.as_object_mut() else {
            break;
        };
        obj.insert("truncated".into(), Value::Bool(true));
        if let Some(qs) = obj
            .get_mut("pending_questions")
            .and_then(Value::as_array_mut)
            && !qs.is_empty()
        {
            // 先丢弃较早的冗余待决提问，避免海量提问反向抹空核心正文 `text`。
            let drop_n = if qs.len() > 16 { qs.len() / 2 } else { 1 };
            qs.drain(..drop_n);
            continue;
        }
        if let Some(err) = obj.get_mut("error")
            && let Some(len) = err.as_str().map(str::len)
            && len > 0
        {
            let next = len / 2;
            let (prefix, _) = truncate_utf8_prefix(err.as_str().unwrap_or_default(), next);
            *err = Value::String(prefix.to_owned());
            continue;
        }
        if let Some(text) = obj.get_mut("text")
            && let Some(len) = text.as_str().map(str::len)
            && len > 0
        {
            cap_string_tail(text, len / 2);
            continue;
        }
        break;
    }
    payload
}

fn trim_child_summary_fields(item: &mut Value) {
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    if let Some(title) = obj.get_mut("title") {
        cap_string_prefix(title, MAX_LIST_TITLE_BYTES);
    }
    if let Some(qs) = obj.get_mut("pending_questions") {
        if let Some(arr) = qs.as_array_mut()
            && arr.len() > MAX_LIST_PENDING_QUESTIONS
        {
            let drop_n = arr.len() - MAX_LIST_PENDING_QUESTIONS;
            arr.drain(..drop_n);
        }
        cap_question_prompts(qs, MAX_LIST_PROMPT_BYTES);
    }
    if let Some(turns) = obj.get_mut("turns").and_then(Value::as_array_mut) {
        for turn in turns {
            if let Some(err) = turn.get_mut("error") {
                cap_string_prefix(err, MAX_LIST_ERROR_BYTES);
            }
        }
    }
}

fn is_priority_child(item: &Value) -> bool {
    if item
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    let has_questions = item
        .get("pending_questions")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let has_unhandled = item
        .get("unhandled_count")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0);
    let is_active = matches!(
        item.get("status").and_then(Value::as_str),
        Some("running" | "waiting_approval")
    );
    has_questions || has_unhandled || is_active
}

fn fits_indices(
    items: &[Value],
    indices: &[usize],
    total_children: usize,
    max_json_bytes: usize,
) -> bool {
    let refs: Vec<&Value> = indices.iter().map(|&idx| &items[idx]).collect();
    pretty_json_len(&TruncatedChildrenProbe {
        children: &refs,
        total_children,
        truncated: true,
    }) <= max_json_bytes
}

/// 将 `mesh_team_list_children` 响应严格收敛在 `max_json_bytes` 内：
/// 未超限时原样返回；超限时先截断各子项冗长字段与提问条数上限，
/// 优先保留活跃/未处理/带提问项，再按尾部最新切片填充剩余预算，确保刚派发的子会话永不被砍掉。
pub(super) fn bound_list_children_payload(items: Vec<Value>, max_json_bytes: usize) -> Value {
    let total_children = items.len();
    let mut payload = json!({ "children": items });
    if pretty_json_len(&payload) <= max_json_bytes {
        return payload;
    }
    let mut items = payload
        .as_object_mut()
        .and_then(|o| o.remove("children"))
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr),
            _ => None,
        })
        .unwrap_or_default();
    for item in &mut items {
        trim_child_summary_fields(item);
    }
    let all_indices: Vec<usize> = (0..items.len()).collect();
    if fits_indices(&items, &all_indices, total_children, max_json_bytes) {
        return json!({
            "children": items,
            "total_children": total_children,
            "truncated": true,
        });
    }

    let mut priority = Vec::new();
    let mut normal = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if is_priority_child(item) {
            priority.push(idx);
        } else {
            normal.push(idx);
        }
    }

    let selected: HashSet<usize> =
        if !fits_indices(&items, &priority, total_children, max_json_bytes) {
            let (mut lo, mut hi) = (0usize, priority.len());
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let tail = &priority[priority.len() - mid..];
                if fits_indices(&items, tail, total_children, max_json_bytes) {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            priority[priority.len() - lo..].iter().copied().collect()
        } else {
            let (mut lo, mut hi) = (0usize, normal.len());
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let mut combined = Vec::with_capacity(priority.len() + mid);
                combined.extend_from_slice(&priority);
                combined.extend_from_slice(&normal[normal.len() - mid..]);
                combined.sort_unstable();
                if fits_indices(&items, &combined, total_children, max_json_bytes) {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            priority
                .iter()
                .chain(normal[normal.len() - lo..].iter())
                .copied()
                .collect()
        };

    let kept: Vec<Value> = items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| selected.contains(&idx).then_some(item))
        .collect();
    json!({
        "children": kept,
        "total_children": total_children,
        "truncated": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_read_child_drops_questions_and_error_before_truncating_text() {
        let huge_questions: Vec<Value> = (0..30)
            .map(|i| {
                json!({
                    "request_id": format!("q{i}"),
                    "prompt": format!("提问正文-{i}-{}", "问".repeat(300)),
                })
            })
            .collect();
        let payload = json!({
            "child_id": "c1",
            "turn_id": "t1",
            "round": 1,
            "status": "error",
            "handled": true,
            "text": "核心结论：全部检查已通过",
            "truncated": false,
            "error": "错误详情".repeat(400),
            "pending_questions": huge_questions,
        });
        let bounded = bound_read_child_payload(payload, 512);
        assert!(pretty_json_len(&bounded) <= 512);
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["child_id"], "c1");
        assert_eq!(
            bounded["text"], "核心结论：全部检查已通过",
            "海量 pending_questions 与长 error 绝不得抹空核心正文 text"
        );
    }

    #[test]
    fn bound_read_child_still_truncates_huge_text_when_needed() {
        let payload = json!({
            "child_id": "c1",
            "turn_id": "t1",
            "round": 1,
            "status": "done",
            "handled": true,
            "text": "结论尾声".repeat(400),
            "truncated": false,
            "error": null,
            "pending_questions": [],
        });
        let bounded = bound_read_child_payload(payload, 512);
        assert!(pretty_json_len(&bounded) <= 512);
        assert_eq!(bounded["truncated"], true);
        assert!(
            bounded["text"]
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.ends_with("结论尾声"))
        );
    }

    #[test]
    fn bound_list_children_keeps_priority_items_latest_tail_and_caps_questions() {
        let small = vec![json!({ "child_id": "c1", "title": "短标题" })];
        let untouched = bound_list_children_payload(small, 4096);
        assert!(untouched.get("truncated").is_none());

        let many: Vec<Value> = (0..40)
            .map(|i| {
                let status = if i == 2 { "running" } else { "idle" };
                let unhandled_count = if i == 5 { 2 } else { 0 };
                let pending_questions: Vec<Value> = if i == 8 {
                    (0..15)
                        .map(|q| {
                            json!({
                                "request_id": format!("q{q}"),
                                "prompt": format!("问-{q}-{}", "详".repeat(60)),
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                json!({
                    "child_id": format!("child-{i:02}"),
                    "title": format!("标题-{i}-{}", "长".repeat(120)),
                    "status": status,
                    "archived": false,
                    "unhandled_count": unhandled_count,
                    "turns": [{ "turn_id": "t1", "error": "错".repeat(300) }],
                    "pending_questions": pending_questions,
                })
            })
            .collect();
        let bounded = bound_list_children_payload(many, 8 * 1024);
        assert!(pretty_json_len(&bounded) <= 8 * 1024);
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["total_children"], 40);

        let kept = bounded["children"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v["child_id"].as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert!(kept.len() > 3 && kept.len() < 40);
        // 活跃/未处理/带提问的早期子项必须保留，同时尾部最新派发子项必须保留、最老历史项被裁剪。
        assert!(kept.contains(&"child-02"), "运行中子项必须保留: {kept:?}");
        assert!(kept.contains(&"child-05"), "未处理子项必须保留: {kept:?}");
        assert!(kept.contains(&"child-08"), "带提问子项必须保留: {kept:?}");
        assert!(kept.contains(&"child-39"), "最新尾部子项必须保留: {kept:?}");
        assert!(
            !kept.contains(&"child-00"),
            "最老已完成历史项应优先被裁: {kept:?}"
        );

        let child08 = bounded["children"]
            .as_array()
            .and_then(|arr| arr.iter().find(|v| v["child_id"] == "child-08"))
            .and_then(|v| v["pending_questions"].as_array());
        assert!(
            child08.is_some_and(|qs| qs.len() == MAX_LIST_PENDING_QUESTIONS
                && qs.last().and_then(|q| q["request_id"].as_str()) == Some("q14"))
        );
    }
}
