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
    let normalize = |p: &str| {
        let mut s = p.trim().replace('\\', "/");
        while let Some(rest) = s.strip_prefix("./") {
            s = rest.to_owned();
        }
        s
    };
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
        expected_call_id.map(str::trim).filter(|s| !s.is_empty()),
        ["toolUseId", "tool_use_id"].into_iter().find_map(|key| {
            str_field(result, key)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }),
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
                return ClaudeToolResultDiff::Patch(
                    out.strip_suffix('\n').unwrap_or(&out).to_owned(),
                );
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
    let orig = ["originalFile", "original_file"]
        .into_iter()
        .find_map(|key| str_field(result, key));
    let updated = ["content", "updatedFile"]
        .into_iter()
        .find_map(|key| str_field(result, key));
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
        let old = ["oldText", "old_text"]
            .into_iter()
            .find_map(|key| str_field(item, key));
        let new = ["newText", "new_text"]
            .into_iter()
            .find_map(|key| str_field(item, key));
        if let Some(patch) = format_text_diff(path, old, new) {
            sections.push(patch);
        }
    }
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

/// 判断 `--- ` / `+++ ` 文件头是否属于标准 unified diff（如 `a/`、`b/`、`/dev/null`），而非裸删改行。
fn is_unified_file_pair(first: &str, second: &str) -> bool {
    let is_old = first.starts_with("--- a/")
        || first.starts_with("--- b/")
        || first.starts_with("--- /dev/null");
    let is_new = second.starts_with("+++ b/")
        || second.starts_with("+++ a/")
        || second.starts_with("+++ /dev/null");
    is_old && is_new
}

fn is_git_meta_line(line: &str) -> bool {
    [
        "diff --git ",
        "index ",
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "similarity index ",
        "dissimilarity index ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn has_complete_patch_header(body: &str) -> bool {
    let mut lines = body.lines().peekable();
    let Some(first) = lines.peek().copied() else {
        return false;
    };
    if first.starts_with("diff --git ") {
        return true;
    }
    if is_git_meta_line(first) {
        while let Some(line) = lines.peek().copied() {
            if is_git_meta_line(line) {
                lines.next();
            } else {
                break;
            }
        }
        return match (lines.next(), lines.next()) {
            (Some(old_hdr), Some(new_hdr)) => is_unified_file_pair(old_hdr, new_hdr),
            _ => false,
        };
    }
    matches!(
        (lines.next(), lines.next(), lines.next()),
        (Some(old_hdr), Some(new_hdr), Some(third))
            if (old_hdr.starts_with("--- ") && new_hdr.starts_with("+++ ") && third.starts_with("@@ "))
    ) || {
        let mut hdr_lines = body.lines();
        matches!(
            (hdr_lines.next(), hdr_lines.next(), hdr_lines.next()),
            (Some(old_hdr), Some(new_hdr), None) if is_unified_file_pair(old_hdr, new_hdr)
        )
    }
}

fn is_binary_patch(body: &str) -> bool {
    let has_hunk = body.lines().any(|line| line.starts_with("@@ "));
    !has_hunk
        && body
            .lines()
            .any(|line| line == "GIT binary patch" || line.starts_with("Binary files "))
}

/// 归一化 Codex `fileChange.changes[].diff` 为标准单文件 unified diff（补全缺失的文件头与 `@@` hunk 头）。
pub(crate) fn normalize_file_patch(path: &str, raw_diff: &str) -> String {
    let trimmed = raw_diff.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return String::new();
    }
    // 整体均为 CRLF 时统一规范为 LF，避免拼接 LF 文件头后出现混合换行。
    let all_crlf = trimmed.contains("\r\n") && !trimmed.split("\r\n").any(|seg| seg.contains('\n'));
    let owned_body;
    let body = if all_crlf {
        owned_body = trimmed.replace("\r\n", "\n");
        owned_body.as_str()
    } else {
        trimmed
    };
    if is_binary_patch(body) || has_complete_patch_header(body) {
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

    #[test]
    fn windows_rel_paths_call_id_aliases_binary_crlf_and_trailing_blank_lines() {
        // Windows .\ 相对路径必须与 ./ 等价，命中 NoChange 防护。
        let same = json!({
            "filePath": ".\\src\\a.rs",
            "structuredPatch": [],
            "originalFile": "x",
            "content": "x"
        });
        assert_eq!(
            extract_claude_tool_result_diff(Some(&same), Some("c1"), Some("./src/a.rs")),
            ClaudeToolResultDiff::NoChange
        );
        // toolUseId 为空串时必须继续回退 tool_use_id 阻断跨调用串包。
        let mismatch = json!({
            "toolUseId": "",
            "tool_use_id": "other-call",
            "filePath": "src/a.rs",
            "originalFile": "a",
            "content": "b"
        });
        assert_eq!(
            extract_claude_tool_result_diff(Some(&mismatch), Some("c1"), Some("src/a.rs")),
            ClaudeToolResultDiff::Absent
        );
        // 主键 null 不得短路别名回退，structuredPatch 尾空行必须保留。
        let alias = json!({
            "filePath": "src/a.rs",
            "originalFile": null,
            "original_file": "a\n",
            "content": null,
            "updatedFile": "b\n"
        });
        assert!(matches!(
            extract_claude_tool_result_diff(Some(&alias), None, Some("src/a.rs")),
            ClaudeToolResultDiff::Patch(p) if p.contains("-a\n+b")
        ));
        let trailing_blank = json!({
            "filePath": "src/a.rs",
            "structuredPatch": [{
                "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 2,
                "lines": [" a", "+"]
            }]
        });
        let trailing_blank_2 = json!({
            "filePath": "src/a.rs",
            "structuredPatch": [{
                "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 2,
                "lines": [" a", ""]
            }]
        });
        assert!(matches!(
            extract_claude_tool_result_diff(Some(&trailing_blank), None, None),
            ClaudeToolResultDiff::Patch(p) if p.ends_with("\n+")
        ));
        assert!(matches!(
            extract_claude_tool_result_diff(Some(&trailing_blank_2), None, None),
            ClaudeToolResultDiff::Patch(p) if p.ends_with("\n a\n")
        ));
        // ACP oldText: null 时回退 old_text，不伪造 /dev/null 新建。
        let acp = extract_acp_diff_content(&json!({
            "content": [{
                "type": "diff", "path": "a.rs",
                "oldText": null, "old_text": "old\n",
                "newText": null, "new_text": "new\n"
            }]
        }))
        .expect("acp alias");
        assert!(acp.contains("--- a/a.rs") && !acp.contains("/dev/null"));

        // 二进制、index 头、空文件头与全 CRLF 补丁归一化。
        let bin = "GIT binary patch\nliteral 4\n";
        assert_eq!(normalize_file_patch("img.png", bin), bin.trim_end());
        let with_idx = "index 111..222 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -1,1 +1,1 @@\n-a\n+b";
        assert_eq!(normalize_file_patch("x.rs", with_idx), with_idx);
        let empty_hdr = "--- a/empty\n+++ b/empty";
        assert_eq!(normalize_file_patch("empty", empty_hdr), empty_hdr);
        let crlf = "@@ -1,1 +1,1 @@\r\n-old\r\n+new\r\n";
        assert!(!normalize_file_patch("w.txt", crlf).contains('\r'));
    }
}
