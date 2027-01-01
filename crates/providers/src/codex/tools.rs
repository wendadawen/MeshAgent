//! Codex 工具调用（commandExecution / fileChange / mcpToolCall / webSearch）事件解析。
//!
//! 对照 `codex app-server generate-json-schema` 真实 `ThreadItem` 定义：
//! - `webSearch` 在 `item/started` 阶段常下发 `"query": ""`，真实搜索词与 `action`/`results` 在 `item/completed` 到达；
//! - `fileChange` 通过 `changes[].path` 与 `changes[].diff` 描述改动文件与补丁；
//! - `mcpToolCall` 输出字段在 `result.content[].text` / `result.structuredContent` / `error.message`。

use std::sync::atomic::{AtomicU64, Ordering};

use crate::json_util::{
    join_content_text, normalize_tool_id, parse_exit_code_ok, parse_is_error_flag, str_field,
    text_part,
};
use serde_json::Value;

use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};
use crate::traits::DriverEvent;

static NEXT_ANON_ITEM_ID: AtomicU64 = AtomicU64::new(1);

fn resolve_codex_item_id(item: &Value) -> String {
    normalize_tool_id(item.get("id")).unwrap_or_else(|| {
        let seq = NEXT_ANON_ITEM_ID.fetch_add(1, Ordering::Relaxed);
        format!("codex-item-{seq}")
    })
}

pub(crate) fn map_tool_started(params: &Value) -> Vec<DriverEvent> {
    map_tool_started_with_id(params, None)
}

pub(crate) fn map_tool_started_with_id(
    params: &Value,
    call_id_override: Option<String>,
) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = str_field(item, "type").unwrap_or("");
    let call_id = call_id_override.unwrap_or_else(|| resolve_codex_item_id(item));
    let (name, summary) = match kind {
        "commandExecution" => (
            "shell",
            trimmed_str(item, "command").unwrap_or_else(|| "执行命令".to_string()),
        ),
        "fileChange" => ("edit", file_change_summary(item).unwrap_or_default()),
        "mcpToolCall" => ("mcp", mcp_tool_summary(item)),
        "webSearch" => ("search", web_search_summary(item).unwrap_or_default()),
        _ => return Vec::new(),
    };
    vec![DriverEvent::ToolStarted {
        call_id,
        name: name.into(),
        input_summary: truncate_chars(&summary, TOOL_PAYLOAD_GUARD_CHARS),
    }]
}

/// 映射工具完成帧；若为 `commandExecution` 且帧内缺省 `aggregatedOutput`，回退使用流式累计输出。
#[cfg(test)]
pub(crate) fn map_tool_completed_with_output(
    params: &Value,
    buffered_output: Option<String>,
) -> Vec<DriverEvent> {
    map_tool_completed_with_id(params, None, buffered_output)
}

/// 映射工具完成帧，支持使用 `CodexTurnStream` 对匿名/数值工具统一的 `call_id`。
pub(crate) fn map_tool_completed_with_id(
    params: &Value,
    call_id_override: Option<String>,
    buffered_output: Option<String>,
) -> Vec<DriverEvent> {
    let Some(item) = params.get("item") else {
        return Vec::new();
    };
    let kind = str_field(item, "type").unwrap_or("");
    if !matches!(
        kind,
        "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch"
    ) {
        return Vec::new();
    }
    let call_id = call_id_override.unwrap_or_else(|| resolve_codex_item_id(item));
    let status = str_field(item, "status").unwrap_or("completed");
    let has_item_error = item.get("error").is_some_and(is_non_empty_error)
        || (kind == "mcpToolCall"
            && parse_is_error_flag(
                item.pointer("/result/isError")
                    .or_else(|| item.pointer("/result/is_error")),
            ));
    let ok = !matches!(
        status,
        "failed" | "declined" | "error" | "cancelled" | "interrupted"
    ) && parse_exit_code_ok(Some(item))
        && !has_item_error;

    let backfill_input = match kind {
        "webSearch" => web_search_summary(item),
        "fileChange" => file_change_summary(item),
        "commandExecution" => trimmed_str(item, "command"),
        _ => None,
    }
    .map(|s| truncate_chars(&s, TOOL_PAYLOAD_GUARD_CHARS));

    let raw_output = match kind {
        "webSearch" => web_search_output(item),
        "fileChange" => file_change_output(item),
        "mcpToolCall" => mcp_tool_output(item),
        "commandExecution" => generic_tool_output(item).or(buffered_output),
        _ => generic_tool_output(item),
    };
    let output_summary = raw_output
        .map(|s| truncate_chars(&s, TOOL_PAYLOAD_GUARD_CHARS))
        .unwrap_or_default();

    vec![DriverEvent::ToolFinished {
        call_id,
        ok,
        output_summary,
        input_summary: backfill_input,
    }]
}

fn trimmed_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn mcp_tool_summary(item: &Value) -> String {
    let tool = trimmed_str(item, "tool").unwrap_or_else(|| "mcp".to_string());
    let server = trimmed_str(item, "server").unwrap_or_default();
    if server.is_empty() {
        tool
    } else {
        format!("{server}:{tool}")
    }
}

fn web_search_summary(item: &Value) -> Option<String> {
    if let Some(q) = trimmed_str(item, "query") {
        return Some(q);
    }
    let action = item.get("action")?;
    match str_field(action, "type").unwrap_or("") {
        "search" => {
            if let Some(q) = trimmed_str(action, "query") {
                return Some(q);
            }
            let queries: Vec<&str> = action
                .get("queries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            (!queries.is_empty()).then(|| queries.join(" / "))
        }
        "openPage" => trimmed_str(action, "url"),
        "findInPage" => match (trimmed_str(action, "pattern"), trimmed_str(action, "url")) {
            (Some(p), Some(u)) => Some(format!("{p} @ {u}")),
            (Some(p), None) => Some(p),
            (None, Some(u)) => Some(u),
            (None, None) => None,
        },
        _ => None,
    }
}

fn web_search_output(item: &Value) -> Option<String> {
    if let Some(results) = item.get("results").and_then(Value::as_array) {
        let lines: Vec<String> = results
            .iter()
            .filter_map(|entry| {
                let title = trimmed_str(entry, "title");
                let url = trimmed_str(entry, "url");
                let snippet = trimmed_str(entry, "snippet").or_else(|| trimmed_str(entry, "text"));
                match (title, url, snippet) {
                    (Some(t), Some(u), Some(s)) => Some(format!("{t}\n{u}\n{s}")),
                    (Some(t), Some(u), None) => Some(format!("{t} — {u}")),
                    (Some(t), None, Some(s)) => Some(format!("{t}: {s}")),
                    (Some(t), None, None) => Some(t),
                    (None, Some(u), Some(s)) => Some(format!("{u}\n{s}")),
                    (None, Some(u), None) => Some(u),
                    (None, None, Some(s)) => Some(s),
                    (None, None, None) => {
                        let raw = entry.to_string();
                        (raw != "null" && raw != "{}").then_some(raw)
                    }
                }
            })
            .collect();
        if !lines.is_empty() {
            return Some(lines.join("\n\n"));
        }
    }
    let action = item.get("action")?;
    match str_field(action, "type").unwrap_or("") {
        "openPage" => trimmed_str(action, "url").map(|u| format!("打开网页: {u}")),
        "findInPage" => match (trimmed_str(action, "pattern"), trimmed_str(action, "url")) {
            (Some(p), Some(u)) => Some(format!("页内查找「{p}」@ {u}")),
            (Some(p), None) => Some(format!("页内查找「{p}」")),
            _ => None,
        },
        "search" => {
            let queries: Vec<&str> = action
                .get("queries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if queries.len() > 1 {
                Some(queries.join("\n"))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn file_change_summary(item: &Value) -> Option<String> {
    let changes = item.get("changes").and_then(Value::as_array)?;
    let mut paths: Vec<&str> = Vec::new();
    for ch in changes {
        if let Some(p) = str_field(ch, "path")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !paths.contains(&p)
        {
            paths.push(p);
        }
    }
    if paths.is_empty() {
        return None;
    }
    if paths.len() <= 3 {
        Some(paths.join("、"))
    } else {
        Some(format!(
            "{} 等 {} 个文件",
            paths[..3].join("、"),
            paths.len()
        ))
    }
}

fn file_change_output(item: &Value) -> Option<String> {
    let changes = item.get("changes").and_then(Value::as_array)?;
    let mut sections: Vec<String> = changes
        .iter()
        .filter_map(|ch| {
            let path = trimmed_str(ch, "path")?;
            let diff = str_field(ch, "diff").filter(|s| !s.trim().is_empty());
            Some(match diff {
                Some(d) => crate::diff_util::normalize_file_patch(&path, d),
                None => path,
            })
        })
        .collect();
    if sections.is_empty() {
        return None;
    }
    let sep_chars = sections.len().saturating_sub(1).saturating_mul(2);
    // 文件数量极端庞大导致分隔符本身已逼近或超过护栏时，按预算保留前缀并追加省略尾行。
    if sep_chars >= TOOL_PAYLOAD_GUARD_CHARS / 2 {
        let mut out = String::new();
        let mut used = 0usize;
        let mut kept = 0usize;
        for section in &sections {
            let first_line = section.lines().next().unwrap_or(section.as_str());
            let remaining = sections.len().saturating_sub(kept + 1);
            let reserve = if remaining > 0 { 32 } else { 0 };
            let sep = usize::from(!out.is_empty()) * 2;
            let len = first_line.chars().count();
            if used + sep + len + reserve > TOOL_PAYLOAD_GUARD_CHARS {
                break;
            }
            if sep > 0 {
                out.push_str("\n\n");
            }
            out.push_str(first_line);
            used += sep + len;
            kept += 1;
        }
        let omitted = sections.len().saturating_sub(kept);
        if omitted > 0 {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&format!("… 其余 {omitted} 个文件已省略"));
        }
        return Some(truncate_chars(&out, TOOL_PAYLOAD_GUARD_CHARS));
    }
    let lens: Vec<usize> = sections.iter().map(|s| s.chars().count()).collect();
    let total_chars: usize = lens.iter().copied().fold(sep_chars, usize::saturating_add);
    if total_chars <= TOOL_PAYLOAD_GUARD_CHARS {
        return Some(sections.join("\n\n"));
    }
    // 水位线公平分配单文件字符预算：小文件完整保留，剩余预算均分给大文件，保证每个文件头绝不丢失。
    let avail = TOOL_PAYLOAD_GUARD_CHARS.saturating_sub(sep_chars);
    let mut order: Vec<usize> = (0..sections.len()).collect();
    order.sort_by_key(|&i| lens[i]);
    let mut remaining_budget = avail;
    let mut remaining_files = sections.len();
    let mut per_large_cap = avail / sections.len().max(1);
    for &idx in &order {
        let fair = remaining_budget / remaining_files.max(1);
        if lens[idx] <= fair {
            remaining_budget = remaining_budget.saturating_sub(lens[idx]);
            remaining_files = remaining_files.saturating_sub(1);
        } else {
            per_large_cap = fair;
            break;
        }
    }
    for (idx, section) in sections.iter_mut().enumerate() {
        if lens[idx] > per_large_cap {
            *section = truncate_patch_section(section, per_large_cap);
        }
    }
    Some(sections.join("\n\n"))
}

fn truncate_patch_section(section: &str, max_chars: usize) -> String {
    if max_chars <= 2 {
        return truncate_chars(section, max_chars);
    }
    let line_limit = max_chars.saturating_sub(2);
    let mut kept = String::new();
    let mut used = 0usize;
    for line in section.lines() {
        let line_chars = line.chars().count();
        let sep = usize::from(!kept.is_empty());
        if used + sep + line_chars > line_limit {
            break;
        }
        if sep > 0 {
            kept.push('\n');
        }
        kept.push_str(line);
        used += sep + line_chars;
    }
    if kept.is_empty() {
        return truncate_chars(section, max_chars);
    }
    kept.push_str("\n…");
    kept
}

fn mcp_tool_output(item: &Value) -> Option<String> {
    if let Some(result) = item.get("result") {
        if let Some(content) = result.get("content").and_then(Value::as_array)
            && let Some(text) = join_content_text(content.iter().filter_map(text_part))
        {
            return Some(text);
        }
        if let Some(structured) = result.get("structuredContent")
            && !structured.is_null()
        {
            let raw = structured.to_string();
            if raw != "{}" && raw != "[]" {
                return Some(raw);
            }
        }
    }
    generic_tool_output(item)
}

pub(super) fn is_non_empty_error(val: &Value) -> bool {
    match val {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        _ => true,
    }
}

fn generic_tool_output(item: &Value) -> Option<String> {
    let candidates = [
        item.get("aggregatedOutput"),
        item.get("output"),
        item.get("error").and_then(|e| e.get("message").or(Some(e))),
    ];
    candidates.into_iter().flatten().find_map(|val| {
        if let Some(s) = val.as_str() {
            let trimmed = s.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if is_non_empty_error(val) {
            let raw = val.to_string();
            return (!raw.is_empty() && raw != "null").then_some(raw);
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn web_search_backfills_real_query_and_results_from_completed_item() {
        // 真实 codex app-server 在 item/started 常下发 query: ""，在 item/completed 才给出真实搜索词与结果
        let started = map_tool_started(&json!({
            "item": { "type": "webSearch", "id": "ws-1", "query": "", "action": null }
        }));
        assert!(matches!(
            started.as_slice(),
            [DriverEvent::ToolStarted { call_id, name, input_summary }]
                if call_id == "ws-1" && name == "search" && input_summary.is_empty()
        ));

        let completed = map_tool_completed_with_output(
            &json!({
            "item": {
                "type": "webSearch",
                "id": "ws-1",
                "query": "",
                "action": {
                    "type": "search",
                    "query": "rust tokio channel select",
                    "queries": ["rust tokio channel select"]
                },
                "results": [
                    { "title": "Rust Tokio Select", "url": "https://example.com/select" }
                ]
            }
            }),
            None,
        );
        assert!(matches!(
            completed.as_slice(),
            [DriverEvent::ToolFinished {
                call_id,
                ok: true,
                input_summary: Some(q),
                output_summary,
            }] if call_id == "ws-1"
                && q == "rust tokio channel select"
                && output_summary.contains("Rust Tokio Select")
        ));
    }

    #[test]
    fn web_search_open_page_and_file_change_and_mcp_extract_real_fields() {
        let open_page = map_tool_completed_with_output(
            &json!({
            "item": {
                "type": "webSearch",
                "id": "ws-2",
                "query": "",
                "action": { "type": "openPage", "url": "https://docs.example.com/en/latest/" }
            }
            }),
            None,
        );
        assert!(matches!(
            open_page.as_slice(),
            [DriverEvent::ToolFinished {
                input_summary: Some(url),
                output_summary,
                ..
            }] if url == "https://docs.example.com/en/latest/"
                && output_summary.contains("https://docs.example.com/en/latest/")
        ));

        let fc = map_tool_completed_with_output(
            &json!({
            "item": {
                "type": "fileChange",
                "id": "fc-1",
                "status": "completed",
                "changes": [
                    { "path": "src/main.rs", "kind": "update", "diff": "+println!(\"hi\");" }
                ]
            }
            }),
            None,
        );
        assert!(matches!(
            fc.as_slice(),
            [DriverEvent::ToolFinished {
                input_summary: Some(paths),
                output_summary,
                ..
            }] if paths == "src/main.rs" && output_summary.contains("+println!")
        ));

        let mcp = map_tool_completed_with_output(
            &json!({
            "item": {
                "type": "mcpToolCall",
                "id": "mcp-1",
                "server": "mesh_bg",
                "tool": "mesh_bg_list",
                "status": "completed",
                "result": {
                    "content": [{ "type": "text", "text": "2 tasks running" }]
                }
            }
            }),
            None,
        );
        assert!(matches!(
            mcp.as_slice(),
            [DriverEvent::ToolFinished {
                output_summary,
                ok: true,
                ..
            }] if output_summary == "2 tasks running"
        ));

        // mcpToolCall 的 result.isError=true 或非空 error 必须判失败。
        let mcp_is_err = map_tool_completed_with_output(
            &json!({
                "item": {
                    "type": "mcpToolCall",
                    "id": "mcp-2",
                    "status": "completed",
                    "result": { "isError": true, "content": [{ "type": "text", "text": "bad arg" }] }
                }
            }),
            None,
        );
        assert!(matches!(
            mcp_is_err.as_slice(),
            [DriverEvent::ToolFinished { ok: false, output_summary, .. }] if output_summary == "bad arg"
        ));

        let mcp_err_obj = map_tool_completed_with_output(
            &json!({
                "item": {
                    "type": "mcpToolCall",
                    "id": "mcp-3",
                    "status": "completed",
                    "error": { "message": "upstream timeout" }
                }
            }),
            None,
        );
        assert!(matches!(
            mcp_err_obj.as_slice(),
            [DriverEvent::ToolFinished { ok: false, output_summary, .. }] if output_summary == "upstream timeout"
        ));
    }

    #[test]
    fn file_change_preserves_trailing_blank_context_line_across_multiple_files() {
        let fc = map_tool_completed_with_output(
            &json!({
            "item": {
                "type": "fileChange",
                "id": "fc-multi",
                "status": "completed",
                "changes": [
                    {
                        "path": "src/a.rs",
                        "kind": "update",
                        "diff": "@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n \n"
                    },
                    {
                        "path": "src/b.rs",
                        "kind": "update",
                        "diff": "@@ -1,2 +1,2 @@\n-let y = 1;\n+let y = 2;\n \n"
                    }
                ]
            }
            }),
            None,
        );
        let [DriverEvent::ToolFinished { output_summary, .. }] = fc.as_slice() else {
            panic!("expected ToolFinished");
        };
        assert_eq!(
            output_summary,
            concat!(
                "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n ",
                "\n\n",
                "--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,2 +1,2 @@\n-let y = 1;\n+let y = 2;\n ",
            )
        );
    }
}
