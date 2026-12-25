//! 三家驱动共用的编辑工具补丁归一化工具：将结构化 diff / 前后文本 / 零散补丁统一为标准 unified diff。

use serde_json::Value;

use crate::json_util::str_field;
use crate::line_diff::format_text_diff;

/// 判断文本是否已包含可读的 unified diff 头或 hunk。
pub(crate) fn looks_like_unified_diff(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with("diff --git ") || line.starts_with("@@ "))
}

/// Claude 编辑工具结果 Diff 提取三态：
/// - `Patch`：已从 `toolUseResult` 提取出权威补丁；
/// - `NoChange`：`toolUseResult` 明确表明目标文件无实际变更（如 `Write` 写入相同内容，禁止回退伪造整文件新建）；
/// - `Absent`：当前结果未携带对应工具的结构化补丁（允许回退使用 `tool_use.input` 预生成补丁）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeToolResultDiff {
    Patch(String),
    NoChange,
    Absent,
}

/// 判断工具名是否属于 Claude 编辑类工具。
pub(crate) fn is_claude_edit_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "edit" | "multiedit" | "write" | "notebookedit"
    )
}

/// 从 Claude 编辑工具 `input` 提取目标文件路径（覆盖 `file_path` / `notebook_path` / `path`）。
pub(crate) fn extract_claude_edit_target_path(input: &Value) -> Option<String> {
    [
        "file_path",
        "filePath",
        "notebook_path",
        "notebookPath",
        "path",
    ]
    .into_iter()
    .find_map(|key| {
        str_field(input, key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
    .map(str::to_owned)
}

fn extract_result_path(result: &Value) -> Option<&str> {
    [
        "filePath",
        "file_path",
        "notebookPath",
        "notebook_path",
        "path",
    ]
    .into_iter()
    .find_map(|key| {
        str_field(result, key)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn paths_refer_to_same_target(expected: &str, actual: &str) -> bool {
    let normalize = |p: &str| p.trim().trim_start_matches("./").replace('\\', "/");
    let exp = normalize(expected);
    let act = normalize(actual);
    if exp == act {
        return true;
    }
    let boundary_suffix = |longer: &str, shorter: &str| {
        longer
            .strip_suffix(shorter)
            .is_some_and(|prefix| prefix.ends_with('/'))
    };
    boundary_suffix(&exp, &act) || boundary_suffix(&act, &exp)
}

/// 从 Claude `toolUseResult` 提取与当前 `call_id` / `expected_path` 精确绑定的三态 Diff。
pub(crate) fn extract_claude_tool_result_diff(
    result: Option<&Value>,
    expected_call_id: Option<&str>,
    expected_path: Option<&str>,
) -> ClaudeToolResultDiff {
    let Some(result) = result.filter(|v| v.is_object()) else {
        return ClaudeToolResultDiff::Absent;
    };
    if let (Some(exp_id), Some(res_id)) = (
        expected_call_id.filter(|s| !s.is_empty()),
        str_field(result, "toolUseId")
            .or_else(|| str_field(result, "tool_use_id"))
            .filter(|s| !s.is_empty()),
    ) && exp_id != res_id
    {
        return ClaudeToolResultDiff::Absent;
    }
    let Some(path) = extract_result_path(result) else {
        return ClaudeToolResultDiff::Absent;
    };
    if let Some(exp_path) = expected_path.filter(|s| !s.is_empty())
        && !paths_refer_to_same_target(exp_path, path)
    {
        return ClaudeToolResultDiff::Absent;
    }
    let mut empty_patch_non_create = false;
    if let Some(hunks) = result.get("structuredPatch").and_then(Value::as_array) {
        if !hunks.is_empty() {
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
                return ClaudeToolResultDiff::Patch(out.trim_end_matches('\n').to_owned());
            }
        } else if str_field(result, "type") != Some("create") {
            empty_patch_non_create = true;
        }
    }
    if str_field(result, "type") == Some("create")
        && let Some(content) = result.get("content").and_then(Value::as_str)
    {
        return match format_text_diff(path, None, Some(content)) {
            Some(patch) => ClaudeToolResultDiff::Patch(patch),
            None => ClaudeToolResultDiff::NoChange,
        };
    }
    let orig = result
        .get("originalFile")
        .or_else(|| result.get("original_file"))
        .and_then(Value::as_str);
    let updated = result
        .get("content")
        .or_else(|| result.get("updatedFile"))
        .and_then(Value::as_str);
    if let (Some(old), Some(new)) = (orig, updated) {
        return match format_text_diff(path, Some(old), Some(new)) {
            Some(patch) => ClaudeToolResultDiff::Patch(patch),
            None => ClaudeToolResultDiff::NoChange,
        };
    }
    if empty_patch_non_create {
        return ClaudeToolResultDiff::NoChange;
    }
    ClaudeToolResultDiff::Absent
}

/// 从 Claude `Edit` / `MultiEdit` / `Write` / `NotebookEdit` 的 `tool_use.input` 预生成兜底 unified diff。
pub(crate) fn extract_claude_edit_input_diff(name: &str, input: &Value) -> Option<String> {
    let path_buf = extract_claude_edit_target_path(input)?;
    let path = path_buf.as_str();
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
    if name.eq_ignore_ascii_case("notebookedit") {
        let mode = str_field(input, "edit_mode").unwrap_or("replace");
        let old_src = input.get("old_source").and_then(Value::as_str);
        let new_src = input.get("new_source").and_then(Value::as_str);
        return match mode {
            "delete" => format_text_diff(path, Some(old_src?), Some("")),
            "insert" => format_text_diff(path, Some(""), Some(new_src?)),
            _ => format_text_diff(path, Some(old_src.unwrap_or("")), Some(new_src?)),
        };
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
    let body = raw_diff.trim_matches(['\r', '\n']);
    if body.is_empty() {
        return String::new();
    }
    let mut lines = body.lines();
    // 要求 `--- ` / `+++ ` 后紧跟 `@@ ` hunk 头才判为完整文件头，防止删 `-- ` + 增 `++ ` 裸补丁被误判。
    let has_file_header = body.starts_with("diff --git ")
        || matches!(
            (lines.next(), lines.next(), lines.next()),
            (Some(first), Some(second), Some(third))
                if first.starts_with("--- ")
                    && second.starts_with("+++ ")
                    && third.starts_with("@@ ")
        );
    if has_file_header {
        return body.to_owned();
    }
    if body.lines().any(|line| line.starts_with("@@ ")) {
        return format!("--- a/{path}\n+++ b/{path}\n{body}");
    }
    let mut old_n = 0usize;
    let mut new_n = 0usize;
    for line in body.lines() {
        if line.starts_with('-') {
            old_n += 1;
        } else if line.starts_with('+') {
            new_n += 1;
        } else if !line.starts_with('\\') {
            old_n += 1;
            new_n += 1;
        }
    }
    let old_start = usize::from(old_n > 0);
    let new_start = usize::from(new_n > 0);
    format!("--- a/{path}\n+++ b/{path}\n@@ -{old_start},{old_n} +{new_start},{new_n} @@\n{body}")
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
                "path": "src/config/settings.py",
                "oldText": "X = 1\n",
                "newText": "X = 2\n"
            }]
        }))
        .unwrap();
        assert!(acp.contains("--- a/src/config/settings.py\n+++ b/src/config/settings.py"));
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
        let patch = match extract_claude_tool_result_diff(msg.get("toolUseResult"), None, None) {
            ClaudeToolResultDiff::Patch(p) => p,
            other => panic!("expected Patch, got {other:?}"),
        };
        assert!(patch.contains("@@ -10,2 +10,2 @@"));
        assert!(patch.contains("-const b = 2;\n+const b = 3;"));

        let codex = normalize_file_patch("src/main.rs", "+println!(\"hi\");");
        assert!(codex.contains("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -0,0 +1,1 @@"));
    }

    #[test]
    fn normalize_file_patch_preserves_context_spaces_and_handles_deleted_dash_comments() {
        // 1) 首尾上下文空格与空上下文行 `' '` 均须保留，避免 hunk 行数错位。
        let with_hunk = normalize_file_patch(
            "src/a.rs",
            "\r\n@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n \r\n",
        );
        assert_eq!(
            with_hunk,
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n "
        );

        let bare_context = normalize_file_patch("src/b.rs", " fn keep() {}\n-old\n+new\n \n");
        assert_eq!(
            bare_context,
            "--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1,3 +1,3 @@\n fn keep() {}\n-old\n+new\n "
        );

        // 2) 删除 `-- ` 注释或同时新增 `++ ` 行的裸补丁不得被误判为已有 unified diff 文件头。
        let sql_comment = normalize_file_patch("db/init.sql", "--- old comment\n+-- new comment\n");
        assert_eq!(
            sql_comment,
            "--- a/db/init.sql\n+++ b/db/init.sql\n@@ -1,1 +1,1 @@\n--- old comment\n+-- new comment"
        );
        let dash_plus_bare = normalize_file_patch("doc.md", "--- old line\n+++ new line\n");
        assert_eq!(
            dash_plus_bare,
            "--- a/doc.md\n+++ b/doc.md\n@@ -1,1 +1,1 @@\n--- old line\n+++ new line"
        );
        let single_del = normalize_file_patch("db/drop.sql", "--- removed comment\n");
        assert_eq!(
            single_del,
            "--- a/db/drop.sql\n+++ b/db/drop.sql\n@@ -1,1 +0,0 @@\n--- removed comment"
        );
        assert_eq!(normalize_file_patch("empty.rs", "\r\n"), "");

        // 3) 确实带有 `--- ` 与 `+++ ` 文件头的完整补丁保持原样且不丢尾空上下文行。
        let full = "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n \n";
        assert_eq!(
            normalize_file_patch("x.rs", full),
            "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n-a\n+b\n "
        );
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
