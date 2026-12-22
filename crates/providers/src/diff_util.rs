//! 三家驱动共用的编辑工具补丁归一化工具：将结构化 diff / 前后文本 / 零散补丁统一为标准 unified diff。

use serde_json::Value;

use crate::json_util::str_field;

const CONTEXT_LINES: usize = 3;
const MAX_SYNTHETIC_LINES: usize = 400;

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.lines().collect()
}

/// 将单文件前后文本转为紧凑标准 unified diff（自动裁去公共首尾并保留 3 行上下文；内容相同返回 `None`）。
pub(crate) fn format_text_diff(
    path: &str,
    old_text: Option<&str>,
    new_text: Option<&str>,
) -> Option<String> {
    let clean_path = path.trim();
    if clean_path.is_empty() {
        return None;
    }
    let old = old_text.unwrap_or("");
    let new = new_text.unwrap_or("");
    if old == new || (old.is_empty() && new.is_empty()) {
        return None;
    }

    let old_lines = split_lines(old);
    let new_lines = split_lines(new);

    // 新增文件
    if old_lines.is_empty() {
        let count = new_lines.len().min(MAX_SYNTHETIC_LINES);
        let mut out = format!("--- /dev/null\n+++ b/{clean_path}\n@@ -0,0 +1,{count} @@\n");
        for line in new_lines.iter().take(count) {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        return Some(out.trim_end_matches('\n').to_owned());
    }

    // 删除文件
    if new_lines.is_empty() {
        let count = old_lines.len().min(MAX_SYNTHETIC_LINES);
        let mut out = format!("--- a/{clean_path}\n+++ /dev/null\n@@ -1,{count} +0,0 @@\n");
        for line in old_lines.iter().take(count) {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        return Some(out.trim_end_matches('\n').to_owned());
    }

    // 修改文件：裁剪公共前缀与公共后缀，仅保留改动区与前后上下文
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    let ctx_start = prefix.saturating_sub(CONTEXT_LINES);
    let old_ctx_end = (old_mid_end + CONTEXT_LINES).min(old_lines.len());
    let new_ctx_end = (new_mid_end + CONTEXT_LINES).min(new_lines.len());

    let old_count = old_ctx_end.saturating_sub(ctx_start);
    let new_count = new_ctx_end.saturating_sub(ctx_start);
    let mut out = format!(
        "--- a/{clean_path}\n+++ b/{clean_path}\n@@ -{},{} +{},{} @@\n",
        ctx_start + 1,
        old_count,
        ctx_start + 1,
        new_count
    );

    let mut emitted = 0usize;
    for line in &old_lines[ctx_start..prefix] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
        emitted += 1;
    }
    for line in &old_lines[prefix..old_mid_end] {
        if emitted >= MAX_SYNTHETIC_LINES {
            break;
        }
        out.push('-');
        out.push_str(line);
        out.push('\n');
        emitted += 1;
    }
    for line in &new_lines[prefix..new_mid_end] {
        if emitted >= MAX_SYNTHETIC_LINES {
            break;
        }
        out.push('+');
        out.push_str(line);
        out.push('\n');
        emitted += 1;
    }
    for line in &old_lines[old_mid_end..old_ctx_end] {
        if emitted >= MAX_SYNTHETIC_LINES {
            break;
        }
        out.push(' ');
        out.push_str(line);
        out.push('\n');
        emitted += 1;
    }
    Some(out.trim_end_matches('\n').to_owned())
}

/// 判断文本是否已包含可读的 unified diff 头或 hunk。
pub(crate) fn looks_like_unified_diff(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("diff --git ") || line.starts_with("@@ "))
}

/// 从 Claude `toolUseResult` 提取标准 unified diff（优先读取 `structuredPatch`，兼容新建文件 `content`）。
pub(crate) fn extract_claude_tool_result_diff(msg: &Value) -> Option<String> {
    let result = msg.get("toolUseResult")?;
    let path = str_field(result, "filePath")
        .or_else(|| str_field(result, "file_path"))
        .or_else(|| str_field(result, "path"))?
        .trim();
    if path.is_empty() {
        return None;
    }
    if let Some(hunks) = result.get("structuredPatch").and_then(Value::as_array)
        && !hunks.is_empty()
    {
        let mut out = format!("--- a/{path}\n+++ b/{path}\n");
        let mut has_hunk = false;
        for hunk in hunks {
            let old_start = hunk.get("oldStart").and_then(Value::as_u64).unwrap_or(1);
            let old_lines = hunk.get("oldLines").and_then(Value::as_u64).unwrap_or(0);
            let new_start = hunk.get("newStart").and_then(Value::as_u64).unwrap_or(1);
            let new_lines = hunk.get("newLines").and_then(Value::as_u64).unwrap_or(0);
            let Some(lines) = hunk.get("lines").and_then(Value::as_array) else {
                continue;
            };
            out.push_str(&format!(
                "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@\n"
            ));
            for line in lines.iter().filter_map(Value::as_str) {
                out.push_str(line);
                out.push('\n');
            }
            has_hunk = true;
        }
        if has_hunk {
            return Some(out.trim_end_matches('\n').to_owned());
        }
    }
    if str_field(result, "type") == Some("create")
        && let Some(content) = str_field(result, "content")
    {
        return format_text_diff(path, None, Some(content));
    }
    None
}

/// 从 Claude `Edit` / `MultiEdit` / `Write` 的 `tool_use.input` 预生成兜底 unified diff。
pub(crate) fn extract_claude_edit_input_diff(name: &str, input: &Value) -> Option<String> {
    let path = str_field(input, "file_path")
        .or_else(|| str_field(input, "path"))?
        .trim();
    if path.is_empty() {
        return None;
    }
    if name.eq_ignore_ascii_case("edit") {
        return format_text_diff(
            path,
            input.get("old_string").and_then(Value::as_str),
            input.get("new_string").and_then(Value::as_str),
        );
    }
    if name.eq_ignore_ascii_case("multiedit") {
        let edits = input.get("edits").and_then(Value::as_array)?;
        let parts: Vec<String> = edits
            .iter()
            .filter_map(|edit| {
                format_text_diff(
                    path,
                    edit.get("old_string").and_then(Value::as_str),
                    edit.get("new_string").and_then(Value::as_str),
                )
            })
            .collect();
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    if name.eq_ignore_ascii_case("write") {
        let content = input.get("content").and_then(Value::as_str)?;
        return format_text_diff(path, None, Some(content));
    }
    None
}

/// 从 ACP `tool_call_update.content` 提取标准 `type: "diff"` 内容块并格式化为 unified diff。
pub(crate) fn extract_acp_diff_content(update: &Value) -> Option<String> {
    let items = update.get("content")?.as_array()?;
    let mut sections = Vec::new();
    for item in items {
        if str_field(item, "type") != Some("diff") {
            continue;
        }
        let Some(path) = str_field(item, "path") else {
            continue;
        };
        let old = item
            .get("oldText")
            .or_else(|| item.get("old_text"))
            .and_then(Value::as_str);
        let new = item
            .get("newText")
            .or_else(|| item.get("new_text"))
            .and_then(Value::as_str);
        if let Some(patch) = format_text_diff(path, old, new) {
            sections.push(patch);
        }
    }
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

/// 归一化 Codex `fileChange.changes[].diff` 为标准单文件 unified diff（补全缺失的文件头与 `@@` hunk 头）。
pub(crate) fn normalize_file_patch(path: &str, raw_diff: &str) -> String {
    let trimmed = raw_diff.trim();
    if trimmed.starts_with("diff --git ") || trimmed.starts_with("--- ") {
        return trimmed.to_owned();
    }
    if trimmed.lines().any(|line| line.starts_with("@@ ")) {
        return format!("--- a/{path}\n+++ b/{path}\n{trimmed}");
    }
    let mut old_n = 0usize;
    let mut new_n = 0usize;
    for line in trimmed.lines() {
        if line.starts_with('-') {
            old_n += 1;
        } else if line.starts_with('+') {
            new_n += 1;
        } else {
            old_n += 1;
            new_n += 1;
        }
    }
    format!("--- a/{path}\n+++ b/{path}\n@@ -1,{old_n} +1,{new_n} @@\n{trimmed}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn formats_create_edit_delete_and_acp_diff_blocks() {
        let created = format_text_diff("src/new.rs", None, Some("fn a() {}\n")).unwrap();
        assert!(created.contains("--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,1 @@\n+fn a() {}"));

        let edited = format_text_diff(
            "src/lib.rs",
            Some("a\nb\nc\nd\nold\ne\nf\ng\nh\n"),
            Some("a\nb\nc\nd\nnew\ne\nf\ng\nh\n"),
        )
        .unwrap();
        assert!(edited.contains("@@ -2,7 +2,7 @@"));
        assert!(edited.contains("-old\n+new"));
        assert!(!edited.contains("\n a\n"));

        let acp = extract_acp_diff_content(&json!({
            "content": [{
                "type": "diff",
                "path": "vllm/envs.py",
                "oldText": "X = 1\n",
                "newText": "X = 2\n"
            }]
        }))
        .unwrap();
        assert!(acp.contains("--- a/vllm/envs.py\n+++ b/vllm/envs.py"));
        assert!(acp.contains("-X = 1\n+X = 2"));
    }

    #[test]
    fn extracts_claude_structured_patch_and_normalizes_codex_bare_diff() {
        let msg = json!({
            "toolUseResult": {
                "filePath": "src/app.ts",
                "structuredPatch": [{
                    "oldStart": 10,
                    "oldLines": 2,
                    "newStart": 10,
                    "newLines": 2,
                    "lines": [" const a = 1;", "-const b = 2;", "+const b = 3;"]
                }]
            }
        });
        let patch = extract_claude_tool_result_diff(&msg).unwrap();
        assert!(patch.contains("@@ -10,2 +10,2 @@"));
        assert!(patch.contains("-const b = 2;\n+const b = 3;"));

        let codex = normalize_file_patch("src/main.rs", "+println!(\"hi\");");
        assert!(codex.contains("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,0 +1,1 @@"));
    }

    #[test]
    fn claude_and_acp_mappers_preserve_unified_diff_on_edit_tool_finish() {
        // 1) Claude Edit 工具在 tool_result 仅返回一句文本时，用预捕获的 old_string/new_string 补齐 unified diff。
        let mut parser = crate::claude::map::ClaudeTurnParser::new(None);
        let (started, _) = parser.push(&json!({
            "type": "assistant",
            "message": {
                "id": "m1",
                "content": [{
                    "type": "tool_use",
                    "id": "call-edit-1",
                    "name": "Edit",
                    "input": {
                        "file_path": "src/lib.rs",
                        "old_string": "let x = 1;",
                        "new_string": "let x = 2;"
                    }
                }]
            }
        }));
        assert!(started.iter().any(|e| matches!(e, crate::traits::DriverEvent::ToolStarted { call_id, .. } if call_id == "call-edit-1")));
        let (finished, _) = parser.push(&json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call-edit-1",
                    "content": "The file src/lib.rs has been updated successfully."
                }]
            }
        }));
        assert!(finished.iter().any(|e| matches!(
            e,
            crate::traits::DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
            if call_id == "call-edit-1" && output_summary.contains("-let x = 1;\n+let x = 2;")
        )));

        // 2) ACP tool_call_update 同时带普通摘要 rawOutput 和 type=diff content 时，保留可读 unified diff。
        let acp_events = crate::acp::map::map_session_update_with_state(
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "acp-1",
                    "kind": "edit",
                    "status": "completed",
                    "rawOutput": { "message": "Made 1 replacement in src/app.py (+1/-1 lines)" },
                    "content": [{
                        "type": "diff",
                        "path": "src/app.py",
                        "oldText": "DEBUG = False\n",
                        "newText": "DEBUG = True\n"
                    }]
                }
            }),
            true,
        );
        assert!(acp_events.iter().any(|e| matches!(
            e,
            crate::traits::DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }
            if call_id == "acp-1" && output_summary.contains("-DEBUG = False\n+DEBUG = True")
        )));
    }
}
