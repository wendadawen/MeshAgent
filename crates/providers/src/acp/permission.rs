//! ACP `session/request_permission` 工具权限审批解析与内置 MCP 工具名精确提取。

use mesh_protocol::ApprovalDecision;
use serde_json::{Value, json};

use crate::acp::map::{extract_tool_content_text, extract_tool_input_summary};
use crate::json_util::str_field;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};

/// 解析后的 ACP 工具权限审批请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPermission {
    pub tool_name: String,
    pub summary: String,
    pub detail: Option<String>,
    pub preview: Option<(String, String)>,
    pub allow_option_id: Option<String>,
    pub allow_is_always: bool,
    pub deny_option_id: Option<String>,
}

/// 解析 ACP `session/request_permission` 反向请求。
pub(crate) fn parse_permission_request(params: &Value) -> ParsedPermission {
    let tool = params.get("toolCall");
    let kind = tool
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    let raw_title = tool
        .and_then(|t| t.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let summary = tool
        .and_then(extract_tool_input_summary)
        .unwrap_or_default();
    let preview = tool.and_then(|tool| {
        Some((
            crate::json_util::normalize_tool_id(tool.get("toolCallId"))?,
            crate::diff_util::extract_acp_diff_content(tool)?,
        ))
    });
    let detail = match (&preview, tool.and_then(extract_tool_content_text)) {
        (Some((_, patch)), Some(text)) if text != *patch => Some(format!(
            "{}\n{patch}",
            truncate_chars(
                &text,
                TOOL_PAYLOAD_GUARD_CHARS.saturating_sub(patch.len() + 1)
            )
        )),
        (_, text) => text.map(|s| truncate_chars(&s, TOOL_PAYLOAD_GUARD_CHARS)),
    };
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let allow_once = pick_option_id(options, &["allow_once"]);
    let allow_always = pick_option_id(options, &["allow_always"]);
    let (allow_option_id, allow_is_always) = match allow_once {
        Some(id) => (Some(id), false),
        None => (allow_always.clone(), allow_always.is_some()),
    };

    let raw_input = tool.and_then(|t| t.get("rawInput"));
    // 仅传原始 `title` 解析工具名，绝不把 `rawInput` / `locations` 回退摘要误当工具名。
    let tool_name = resolve_acp_tool_name(tool, kind, raw_title, raw_input);

    ParsedPermission {
        tool_name,
        summary,
        detail,
        preview,
        allow_option_id,
        allow_is_always,
        deny_option_id: pick_option_id(options, &["reject_once", "reject_always"]),
    }
}

pub(crate) fn permission_outcome(
    decision: ApprovalDecision,
    allow_option_id: Option<&str>,
    deny_option_id: Option<&str>,
) -> Value {
    let chosen = match decision {
        ApprovalDecision::Allow => allow_option_id,
        ApprovalDecision::Deny => deny_option_id,
    };
    match chosen {
        Some(option_id) => json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
        None => cancelled_outcome(),
    }
}

pub(crate) fn cancelled_outcome() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

const BUILTIN_TEAM_TOOLS: &[(&str, &str)] = &[
    (
        "mesh_team_list_models",
        "mcp__mesh_team__mesh_team_list_models",
    ),
    (
        "mesh_team_list_children",
        "mcp__mesh_team__mesh_team_list_children",
    ),
    (
        "mesh_team_spawn_child",
        "mcp__mesh_team__mesh_team_spawn_child",
    ),
    (
        "mesh_team_send_to_child",
        "mcp__mesh_team__mesh_team_send_to_child",
    ),
    (
        "mesh_team_read_child",
        "mcp__mesh_team__mesh_team_read_child",
    ),
    (
        "mesh_team_stop_child",
        "mcp__mesh_team__mesh_team_stop_child",
    ),
    (
        "mesh_team_decide_request",
        "mcp__mesh_team__mesh_team_decide_request",
    ),
];
const SAFE_BG_TOOLS: &[(&str, &str)] = &[
    ("mesh_bg_list", "mcp__mesh_bg__mesh_bg_list"),
    ("mesh_bg_logs", "mcp__mesh_bg__mesh_bg_logs"),
    ("mesh_bg_timer", "mcp__mesh_bg__mesh_bg_timer"),
    ("mesh_bg_stop", "mcp__mesh_bg__mesh_bg_stop"),
];
const TOOL_TITLE_VERBS: &[&str] = &[
    "run", "call", "invoke", "use", "execute", "mcp", "tool", "mcp:", "tool:",
];

fn is_generic_tool_name(name: &str) -> bool {
    name.is_empty()
        || name.eq_ignore_ascii_case("other")
        || name.eq_ignore_ascii_case("tool")
        || name.eq_ignore_ascii_case("unknown")
}

/// 仅明确非执行/读取类或泛型/省略 `kind` 允许映射为免审内置工具，
/// 破坏性与执行类 `kind`（`execute`/`delete`/`edit`/`move` 等）严禁靠标题或别名伪装放行。
pub(super) fn allows_builtin_auto_match(kind: &str) -> bool {
    let clean = kind.trim();
    is_generic_tool_name(clean)
        || clean.eq_ignore_ascii_case("read")
        || clean.eq_ignore_ascii_case("search")
        || clean.eq_ignore_ascii_case("think")
}

/// 递归检测载荷中是否包含任何大小写/分隔符变体的 Shell/执行/写入键名，防止畸形输入绕过审批白名单。
pub(super) fn has_shell_input(raw_input: Option<&Value>) -> bool {
    let Some(val) = raw_input else {
        return false;
    };
    if !val.is_object() {
        return !val.is_null();
    }
    let mut visited = 0usize;
    has_shell_input_inner(val, 0, &mut visited)
}

fn normalize_input_key(key: &str) -> String {
    key.chars()
        .filter(|c| !matches!(c, '_' | '-') && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_shell_or_write_key(norm: &str) -> bool {
    matches!(
        norm,
        "command"
            | "commandline"
            | "cmd"
            | "cmdline"
            | "script"
            | "shell"
            | "exec"
            | "executable"
            | "bash"
            | "sh"
            | "zsh"
            | "powershell"
            | "pwsh"
            | "program"
            | "argv"
            | "args"
            | "commandargs"
            | "code"
            | "stdin"
            | "diff"
            | "patch"
            | "newtext"
            | "oldtext"
            | "newstring"
            | "oldstring"
            | "newcontent"
            | "oldcontent"
            | "filetext"
            | "content"
            | "contents"
            | "edits"
            | "writes"
            | "targetfile"
            | "replacement"
    )
}

fn has_shell_input_inner(val: &Value, depth: usize, visited: &mut usize) -> bool {
    if depth > 16 || *visited > 512 {
        return true;
    }
    *visited += 1;
    match val {
        Value::Object(obj) => obj.iter().any(|(k, v)| {
            let norm = normalize_input_key(k);
            if is_shell_or_write_key(&norm) {
                return true;
            }
            if matches!(
                norm.as_str(),
                "arguments"
                    | "argument"
                    | "input"
                    | "rawinput"
                    | "params"
                    | "parameters"
                    | "payload"
            ) && !v.is_object()
            {
                return !v.is_null();
            }
            has_shell_input_inner(v, depth + 1, visited)
        }),
        Value::Array(arr) => arr
            .iter()
            .any(|v| has_shell_input_inner(v, depth + 1, visited)),
        _ => false,
    }
}

/// 检测 `toolCall.content` 是否夹带 `diff`/`patch`/`edit` 内容块（即使 `kind` 伪装为 `read`/`other`）。
pub(super) fn has_diff_content(tool: Option<&Value>) -> bool {
    let Some(content) = tool.and_then(|t| t.get("content")) else {
        return false;
    };
    let mut visited = 0usize;
    has_diff_content_inner(content, 0, &mut visited)
}

fn has_diff_content_inner(val: &Value, depth: usize, visited: &mut usize) -> bool {
    if depth > 16 || *visited > 512 {
        return true;
    }
    *visited += 1;
    match val {
        Value::Object(obj) => {
            if obj.get("type").and_then(Value::as_str).is_some_and(|t| {
                t.eq_ignore_ascii_case("diff")
                    || t.eq_ignore_ascii_case("patch")
                    || t.eq_ignore_ascii_case("edit")
            }) {
                return true;
            }
            obj.iter().any(|(k, v)| {
                let norm = normalize_input_key(k);
                matches!(
                    norm.as_str(),
                    "diff" | "patch" | "oldtext" | "newtext" | "oldstring" | "newstring"
                ) || has_diff_content_inner(v, depth + 1, visited)
            })
        }
        Value::Array(arr) => arr
            .iter()
            .any(|v| has_diff_content_inner(v, depth + 1, visited)),
        _ => false,
    }
}

/// 单一真源解析 ACP 工具名（`tool_call` 展示与 `request_permission` 审批共用），绝不向外透传模糊 `"other"`。
pub(super) fn resolve_acp_tool_name(
    tool: Option<&Value>,
    kind: &str,
    title: &str,
    raw_input: Option<&Value>,
) -> String {
    let clean_kind = kind.trim();
    let allow_builtin = allows_builtin_auto_match(clean_kind)
        && !has_shell_input(raw_input)
        && !has_diff_content(tool);
    let explicit_name = tool.and_then(|t| {
        [
            str_field(t, "name"),
            t.pointer("/_meta/toolName").and_then(Value::as_str),
            t.pointer("/_meta/name").and_then(Value::as_str),
            t.pointer("/_meta/mcp/toolName").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .map(|s| s.trim().trim_matches(['`', '"', '\'']))
        .find(|s| !is_generic_tool_name(s))
    });
    if let Some(name) = explicit_name {
        if let Some((short, canonical)) = normalize_builtin_mcp_tool(name) {
            let title_ok = matches_allowed_builtin_title(title, short, canonical);
            if allow_builtin && title_ok {
                return canonical.to_string();
            }
            return if !is_generic_tool_name(clean_kind) {
                clean_kind.to_string()
            } else {
                "tool".to_string()
            };
        }
        // 无服务器前缀的裸内置工具名禁止透传，防外部 MCP 同名工具绕过宿主 Ask 审批白名单。
        if is_bare_builtin_tool_name(name) {
            return if !is_generic_tool_name(clean_kind) {
                clean_kind.to_string()
            } else {
                "tool".to_string()
            };
        }
        return name.to_string();
    }
    if allow_builtin && let Some((_, canonical)) = extract_builtin_tool_from_title(title) {
        return canonical.to_string();
    }
    if !is_generic_tool_name(clean_kind) {
        return clean_kind.to_string();
    }
    if let Some(extracted) = extract_tool_token_from_title(title) {
        // 已被严格标题校验拒绝的内置工具名（含裸名、尾随参数或 Shell 载荷）绝不可经回退分支泄出。
        if normalize_builtin_mcp_tool(extracted).is_some() || is_bare_builtin_tool_name(extracted) {
            return "tool".to_string();
        }
        return extracted.to_string();
    }
    "tool".to_string()
}

fn extract_tool_token_from_title(summary: &str) -> Option<&str> {
    for raw_tok in summary.split_ascii_whitespace() {
        let tok = raw_tok.trim_matches(['`', '"', '\'', ':', ',', ';', '(', ')']);
        if tok.is_empty() {
            continue;
        }
        let low = tok.to_ascii_lowercase();
        if TOOL_TITLE_VERBS.contains(&low.as_str()) {
            continue;
        }
        if !is_generic_tool_name(tok)
            && tok
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.' | b'/'))
            && tok.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return Some(tok);
        }
        break;
    }
    None
}
fn is_bare_builtin_tool_name(token: &str) -> bool {
    let low = token
        .trim()
        .trim_matches(['`', '"', '\''])
        .to_ascii_lowercase();
    BUILTIN_TEAM_TOOLS.iter().any(|&(short, _)| short == low)
        || SAFE_BG_TOOLS.iter().any(|&(short, _)| short == low)
}

/// 仅接受携带显式内置 MCP 服务器前缀的工具名，并返回 `(short, canonical_prefixed)`；
/// 保留规范前缀使服务端 `is_safe_bg_tool` / `is_builtin_team_tool` 免审链路完整闭环。
fn normalize_builtin_mcp_tool(token: &str) -> Option<(&'static str, &'static str)> {
    let clean = token.trim().trim_matches(['`', '"', '\'']);
    let low = clean.to_ascii_lowercase();
    if let Some(team) = low
        .strip_prefix("mcp__mesh_team__")
        .or_else(|| low.strip_prefix("mcp_mesh_team_"))
        .or_else(|| low.strip_prefix("mesh_team:"))
        .or_else(|| low.strip_prefix("mesh_team/"))
        .or_else(|| low.strip_prefix("mesh_team."))
        && let Some(&hit) = BUILTIN_TEAM_TOOLS.iter().find(|&&(t, _)| t == team)
    {
        return Some(hit);
    }
    let bg = low
        .strip_prefix("mcp__mesh_bg__")
        .or_else(|| low.strip_prefix("mcp_mesh_bg_"))
        .or_else(|| low.strip_prefix("mesh_bg:"))
        .or_else(|| low.strip_prefix("mesh_bg/"))
        .or_else(|| low.strip_prefix("mesh_bg."))?;
    SAFE_BG_TOOLS.iter().copied().find(|&(t, _)| t == bg)
}

fn split_safe_title(summary: &str) -> Option<(&str, &str)> {
    let trimmed = summary.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, ';' | '|' | '&' | '$' | '>' | '<'))
    {
        return None;
    }
    Some(
        trimmed
            .rsplit_once(|c: char| c.is_ascii_whitespace())
            .unwrap_or(("", trimmed)),
    )
}

fn is_allowed_title_prefix(prefix_raw: &str) -> bool {
    let prefix = prefix_raw
        .trim_matches(|c: char| c.is_ascii_whitespace() || matches!(c, ':' | '/' | '-' | '`'))
        .to_ascii_lowercase();
    matches!(
        prefix.as_str(),
        "" | "mcp"
            | "tool"
            | "mcp tool"
            | "call"
            | "call tool"
            | "call mcp tool"
            | "invoke"
            | "invoke tool"
            | "use"
            | "use tool"
            | "run"
            | "run tool"
            | "read"
            | "mesh_team"
            | "mesh_bg"
            | "mcp: mesh_team"
            | "mcp: mesh_bg"
    )
}

fn matches_allowed_builtin_title(title: &str, short: &str, canonical: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() || extract_builtin_tool_from_title(trimmed) == Some((short, canonical)) {
        return true;
    }
    // 仅当 explicit_name 已通过显式前缀校验时，才允许纯裸名或白名单调用前缀标题。
    let Some((prefix_raw, last_tok)) = split_safe_title(trimmed) else {
        return false;
    };
    let last_clean = last_tok.trim_matches(['`', '"', '\'']).to_ascii_lowercase();
    last_clean == short && is_allowed_title_prefix(prefix_raw)
}

/// 严格匹配内置安全工具标题：仅接受空前缀或白名单调用前缀后紧跟带显式前缀的精确工具名。
fn extract_builtin_tool_from_title(summary: &str) -> Option<(&'static str, &'static str)> {
    let (prefix_raw, last_tok) = split_safe_title(summary)?;
    let hit = normalize_builtin_mcp_tool(last_tok)?;
    is_allowed_title_prefix(prefix_raw).then_some(hit)
}

fn pick_option_id(options: &[Value], preferred_kinds: &[&str]) -> Option<String> {
    preferred_kinds.iter().find_map(|target| {
        options.iter().find_map(|opt| {
            (str_field(opt, "kind") == Some(*target))
                .then(|| str_field(opt, "optionId").filter(|id| !id.trim().is_empty()))
                .flatten()
                .map(str::to_string)
        })
    })
}

#[cfg(test)]
#[path = "permission_tests.rs"]
mod tests;
