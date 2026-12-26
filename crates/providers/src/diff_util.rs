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

const MAX_DIFF_PATH_BYTES: usize = 1024;
const MAX_STRUCTURED_PATCH_BYTES: usize = 48 * 1024;

/// 清洗并截断补丁文件路径，防止 `\n`/`\r`/`\0` 注入伪造 diff 文件头或撑破体量护栏。
pub(crate) fn sanitize_diff_path(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= MAX_DIFF_PATH_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_DIFF_PATH_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

fn paths_refer_to_same_target(expected: &str, actual: &str) -> bool {
    let exp_dot_anchored = expected.trim().replace('\\', "/").starts_with("./");
    let act_dot_anchored = actual.trim().replace('\\', "/").starts_with("./");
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
    let boundary_suffix = |longer: &str, shorter: &str, shorter_dot_anchored: bool| {
        !shorter_dot_anchored
            && longer
                .strip_suffix(shorter)
                .is_some_and(|prefix| prefix.ends_with('/'))
    };
    boundary_suffix(&exp, &act, act_dot_anchored) || boundary_suffix(&act, &exp, exp_dot_anchored)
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
    let Some(raw_path) = extract_result_path(result) else {
        return ClaudeToolResultDiff::Absent;
    };
    if let Some(exp_path) = expected_path.filter(|s| !s.is_empty())
        && !paths_refer_to_same_target(exp_path, raw_path)
    {
        return ClaudeToolResultDiff::Absent;
    }
    let path_owned = sanitize_diff_path(raw_path);
    let path = path_owned.as_str();
    if path.is_empty() {
        return ClaudeToolResultDiff::Absent;
    }
    let mut empty_patch_non_create = false;
    if let Some(hunks) = result.get("structuredPatch").and_then(Value::as_array) {
        if !hunks.is_empty() {
            let mut out = format!("--- a/{path}\n+++ b/{path}\n");
            let mut has_hunk = false;
            'outer: for hunk in hunks {
                let old_start = hunk.get("oldStart").and_then(Value::as_u64).unwrap_or(1);
                let old_lines = hunk.get("oldLines").and_then(Value::as_u64).unwrap_or(0);
                let new_start = hunk.get("newStart").and_then(Value::as_u64).unwrap_or(1);
                let new_lines = hunk.get("newLines").and_then(Value::as_u64).unwrap_or(0);
                let Some(lines) = hunk.get("lines").and_then(Value::as_array) else {
                    continue;
                };
                let hdr = format!("@@ -{old_start},{old_lines} +{new_start},{new_lines} @@\n");
                if out.len().saturating_add(hdr.len()) > MAX_STRUCTURED_PATCH_BYTES {
                    break;
                }
                out.push_str(&hdr);
                for line in lines.iter().filter_map(Value::as_str) {
                    // 严禁行内换行注入伪造 `+++ b/forged.rs` 文件头，且严格守住 48 KiB 体积护栏。
                    let safe_line: String = line
                        .chars()
                        .map(|c| {
                            if matches!(c, '\n' | '\r' | '\0') {
                                ' '
                            } else {
                                c
                            }
                        })
                        .collect();
                    let rem = MAX_STRUCTURED_PATCH_BYTES.saturating_sub(out.len() + 1);
                    if rem == 0 {
                        has_hunk = true;
                        break 'outer;
                    }
                    let mut end = safe_line.len().min(rem);
                    while end > 0 && !safe_line.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.push_str(&safe_line[..end]);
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
            if is_unified_file_pair(old_hdr, new_hdr) && third.starts_with("@@ ")
    ) || {
        let mut hdr_lines = body.lines();
        matches!(
            (hdr_lines.next(), hdr_lines.next()),
            (Some(old_hdr), Some(new_hdr)) if is_unified_file_pair(old_hdr, new_hdr)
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
    let clean_path = sanitize_diff_path(path);
    let path = clean_path.as_str();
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
#[path = "diff_util_tests.rs"]
mod tests;
