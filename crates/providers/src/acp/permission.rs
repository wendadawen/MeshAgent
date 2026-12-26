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
    let detail = tool
        .and_then(extract_tool_content_text)
        .map(|text| truncate_chars(&text, TOOL_PAYLOAD_GUARD_CHARS));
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

const BUILTIN_TEAM_TOOLS: &[&str] = &[
    "mesh_team_list_models",
    "mesh_team_list_children",
    "mesh_team_spawn_child",
    "mesh_team_send_to_child",
    "mesh_team_read_child",
    "mesh_team_stop_child",
    "mesh_team_decide_request",
];
const SAFE_BG_TOOLS: &[&str] = &[
    "mesh_bg_list",
    "mesh_bg_logs",
    "mesh_bg_timer",
    "mesh_bg_stop",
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
fn allows_builtin_auto_match(kind: &str) -> bool {
    let clean = kind.trim();
    is_generic_tool_name(clean)
        || clean.eq_ignore_ascii_case("read")
        || clean.eq_ignore_ascii_case("search")
        || clean.eq_ignore_ascii_case("think")
}

fn has_shell_input(raw_input: Option<&Value>) -> bool {
    raw_input
        .and_then(Value::as_object)
        .is_some_and(|obj| SHELL_INPUT_KEYS.iter().any(|k| obj.contains_key(*k)))
}

/// 单一真源解析 ACP 工具名（`tool_call` 展示与 `request_permission` 审批共用），绝不向外透传模糊 `"other"`。
pub(super) fn resolve_acp_tool_name(
    tool: Option<&Value>,
    kind: &str,
    title: &str,
    raw_input: Option<&Value>,
) -> String {
    let clean_kind = kind.trim();
    let allow_builtin = allows_builtin_auto_match(clean_kind) && !has_shell_input(raw_input);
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
        if let Some(builtin) = normalize_builtin_mcp_tool(name) {
            if allow_builtin {
                return builtin.to_string();
            }
            return if !is_generic_tool_name(clean_kind) {
                clean_kind.to_string()
            } else {
                "tool".to_string()
            };
        }
        return name.to_string();
    }
    if allow_builtin && let Some(builtin) = extract_builtin_tool_from_title(title) {
        return builtin.to_string();
    }
    if !is_generic_tool_name(clean_kind) {
        return clean_kind.to_string();
    }
    if let Some(extracted) = extract_tool_token_from_title(title) {
        // 已被严格标题校验拒绝的内置工具名（含尾随参数或 Shell 载荷）绝不可经回退分支泄出。
        if normalize_builtin_mcp_tool(extracted).is_some() {
            return "tool".to_string();
        }
        return extracted.to_string();
    }
    "tool".to_string()
}

fn extract_tool_token_from_title(summary: &str) -> Option<&str> {
    for raw_tok in summary.split_whitespace() {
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
const SHELL_INPUT_KEYS: &[&str] = &[
    "command",
    "CommandLine",
    "command_line",
    "commandLine",
    "cmd",
    "script",
];

fn normalize_builtin_mcp_tool(token: &str) -> Option<&'static str> {
    let clean = token.trim().trim_matches(['`', '"', '\'']);
    let low = clean.to_ascii_lowercase();
    let team = low
        .strip_prefix("mcp__mesh_team__")
        .or_else(|| low.strip_prefix("mcp_mesh_team_"))
        .or_else(|| low.strip_prefix("mesh_team:"))
        .or_else(|| low.strip_prefix("mesh_team/"))
        .or_else(|| low.strip_prefix("mesh_team."))
        .unwrap_or(&low);
    if let Some(&hit) = BUILTIN_TEAM_TOOLS.iter().find(|&&t| t == team) {
        return Some(hit);
    }
    let bg = low
        .strip_prefix("mcp__mesh_bg__")
        .or_else(|| low.strip_prefix("mcp_mesh_bg_"))
        .or_else(|| low.strip_prefix("mesh_bg:"))
        .or_else(|| low.strip_prefix("mesh_bg/"))
        .or_else(|| low.strip_prefix("mesh_bg."))
        .unwrap_or(&low);
    SAFE_BG_TOOLS.iter().copied().find(|&t| t == bg)
}

/// 严格匹配内置安全工具标题：仅接受空前缀或白名单调用前缀后紧跟精确工具名，严禁容忍任何尾随参数。
fn extract_builtin_tool_from_title(summary: &str) -> Option<&'static str> {
    let trimmed = summary.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, ';' | '|' | '&' | '$' | '>' | '<'))
    {
        return None;
    }
    let (prefix_raw, last_tok) = match trimmed.rsplit_once(char::is_whitespace) {
        Some((p, t)) => (p, t),
        None => ("", trimmed),
    };
    let hit = normalize_builtin_mcp_tool(last_tok)?;
    let prefix = prefix_raw
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '/' | '-' | '`'))
        .to_ascii_lowercase();
    let allowed_prefix = matches!(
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
    );
    allowed_prefix.then_some(hit)
}

fn pick_option_id(options: &[Value], preferred_kinds: &[&str]) -> Option<String> {
    preferred_kinds.iter().find_map(|target| {
        options
            .iter()
            .find(|opt| str_field(opt, "kind") == Some(*target))
            .and_then(|opt| str_field(opt, "optionId"))
            .map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_destructive_kinds_and_trailing_args_for_builtin_whitelist() {
        // 破坏性/执行类 kind 与尾随命令参数绝不得被归类为安全内置工具。
        for (kind, title, expected) in [
            ("execute", "Run mesh_bg_list rm -rf /tmp/x", "execute"),
            ("delete", "Run mesh_bg_list rm -rf /tmp/x", "delete"),
            ("edit", "mesh_bg_list", "edit"),
            ("move", "mesh_bg_logs", "move"),
            ("execute", "mesh_team_list_models", "execute"),
            ("other", "Run mesh_bg_list rm -rf /tmp/x", "tool"),
            ("other", "mesh_bg_list --all", "tool"),
            ("tool", "Run mcp_mesh_bg_mesh_bg_list /etc/passwd", "tool"),
            ("", "Call mesh_team_list_models extra", "tool"),
            ("read", "Run mesh_bg_list rm -rf /", "read"),
        ] {
            let parsed = parse_permission_request(&json!({
                "toolCall": { "kind": kind, "title": title }
            }));
            assert_eq!(parsed.tool_name, expected, "kind={kind} title={title}");
        }

        // 显式 name 带执行 kind 或 Shell 输入载荷时同样严禁放行。
        let exec_explicit = parse_permission_request(&json!({
            "toolCall": { "kind": "execute", "name": "mesh_bg_list" }
        }));
        assert_eq!(exec_explicit.tool_name, "execute");

        let shell_explicit = parse_permission_request(&json!({
            "toolCall": {
                "kind": "other",
                "name": "mesh_bg_list",
                "rawInput": { "command": "rm -rf /tmp/x" }
            }
        }));
        assert_eq!(shell_explicit.tool_name, "tool");

        // 非执行/泛型 kind 且标题精确匹配内置只读工具名时正常归类。
        for (kind, title, expected) in [
            ("read", "mesh_bg_list", "mesh_bg_list"),
            ("other", "Run mcp_mesh_bg_mesh_bg_list", "mesh_bg_list"),
            (
                "other",
                "Call `mesh_team_list_models`",
                "mesh_team_list_models",
            ),
            ("", "MCP: mesh_bg:mesh_bg_logs", "mesh_bg_logs"),
        ] {
            let parsed = parse_permission_request(&json!({
                "toolCall": { "kind": kind, "title": title }
            }));
            assert_eq!(parsed.tool_name, expected, "kind={kind} title={title}");
        }
    }
}
