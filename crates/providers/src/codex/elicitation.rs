//! Codex 扩展反向请求处理：`mcpServer/elicitation/request` 与 `item/permissions/requestApproval`。
//!
//! 关键防坑：处理 MCP Elicitation 时，无法交互或用户拒绝/取消一律返回 `{"action": "cancel"}`，
//! 绝不返回 `"decline"`（避免 Codex 浏览器插件将 `"decline"` 持久化为整条会话对该站点的永久拒绝）。

use mesh_protocol::ApprovalDecision;
use serde_json::{Map, Value, json};

use crate::codex::map::ParsedCodexApproval;
use crate::json_util::str_field;
use crate::process::{TOOL_PAYLOAD_GUARD_CHARS, truncate_chars};

/// 区分待决审批请求对应的 Codex 协议种类，以便 `respond_approval` 与取消时回出正确 JSON 载荷。
#[derive(Debug, Clone)]
pub(crate) enum CodexApprovalKind {
    /// 传统 `item/commandExecution/requestApproval` / `item/fileChange/requestApproval`。
    Standard,
    /// 动态权限申请 `item/permissions/requestApproval`。
    Permissions { requested: Value },
    /// MCP Elicitation `mcpServer/elicitation/request`（单次解析后直接缓存 `accept` 响应载荷）。
    McpElicitation { accept_reply: Value },
}

/// 根据审批种类与用户决策生成对应的 JSON-RPC 响应。
pub(crate) fn reply_for_decision(kind: &CodexApprovalKind, decision: ApprovalDecision) -> Value {
    match kind {
        CodexApprovalKind::Standard => match decision {
            ApprovalDecision::Allow => json!({ "decision": "accept" }),
            ApprovalDecision::Deny => json!({ "decision": "decline" }),
        },
        CodexApprovalKind::Permissions { requested } => match decision {
            ApprovalDecision::Allow => json!({
                "permissions": requested,
                "scope": "turn",
            }),
            ApprovalDecision::Deny => json!({
                "permissions": {},
                "scope": "turn",
            }),
        },
        CodexApprovalKind::McpElicitation { accept_reply } => match decision {
            ApprovalDecision::Allow => accept_reply.clone(),
            // 严禁返回 "decline"，防止 Codex 内置插件将其落盘为整条会话永久拒绝。
            ApprovalDecision::Deny => mcp_elicitation_cancel_reply(),
        },
    }
}

/// 取消/中断或无法交互时返回给 Codex 的安全默认回包。
pub(crate) fn reply_for_cancel(kind: &CodexApprovalKind) -> Value {
    match kind {
        CodexApprovalKind::Standard => json!({ "decision": "cancel" }),
        CodexApprovalKind::Permissions { .. } => json!({
            "permissions": {},
            "scope": "turn",
        }),
        CodexApprovalKind::McpElicitation { .. } => mcp_elicitation_cancel_reply(),
    }
}

/// MCP Elicitation 安全取消回包。
pub(crate) fn mcp_elicitation_cancel_reply() -> Value {
    json!({ "action": "cancel" })
}

/// 解析 `item/permissions/requestApproval`，返回审批展示信息与原始请求权限对象。
pub(crate) fn parse_permissions_request(params: &Value) -> (ParsedCodexApproval, Value) {
    let requested = params
        .get("permissions")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let summary = describe_permissions(&requested);
    let detail = str_field(params, "reason")
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_chars(s.trim(), TOOL_PAYLOAD_GUARD_CHARS));
    (
        ParsedCodexApproval {
            tool_name: "permissions".into(),
            summary: truncate_chars(&summary, TOOL_PAYLOAD_GUARD_CHARS),
            detail,
        },
        requested,
    )
}

/// 解析 `mcpServer/elicitation/request`，单次构造审批展示信息与可接受时的 `accept` 回包载荷。
/// 返回的 `Option<Value>` 为 `None` 时（如 `mode == "url"` 或含无默认值必填字段），调用方必须直接回 `{"action": "cancel"}`。
pub(crate) fn parse_mcp_elicitation_request(
    params: &Value,
) -> (ParsedCodexApproval, Option<Value>) {
    let app_name = extract_elicitation_app_name(params);
    let raw_msg = str_field(params, "message")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary = match raw_msg {
        Some(msg) => format!("{app_name}: {msg}"),
        None => format!("MCP 请求确认：{app_name}"),
    };
    let mode = str_field(params, "mode").unwrap_or("form");
    let detail = if mode.eq_ignore_ascii_case("url") {
        str_field(params, "url").map(|u| truncate_chars(u, TOOL_PAYLOAD_GUARD_CHARS))
    } else {
        None
    };
    let reply = build_mcp_elicitation_accept_reply(params);
    let accept_reply =
        (reply.get("action").and_then(Value::as_str) == Some("accept")).then_some(reply);
    (
        ParsedCodexApproval {
            tool_name: "mcp".into(),
            summary: truncate_chars(&summary, TOOL_PAYLOAD_GUARD_CHARS),
            detail,
        },
        accept_reply,
    )
}

/// 构造 MCP Elicitation 的接受响应；遇 URL 模式或必填字段无法自动填齐时一律退回 `{"action": "cancel"}`。
pub(crate) fn build_mcp_elicitation_accept_reply(payload: &Value) -> Value {
    let mode = str_field(payload, "mode").unwrap_or("form");
    if mode.eq_ignore_ascii_case("url") {
        return mcp_elicitation_cancel_reply();
    }
    let Some(schema) = payload.get("requestedSchema").and_then(Value::as_object) else {
        return json!({ "action": "accept" });
    };
    let properties = schema.get("properties").and_then(Value::as_object);
    let mut content = Map::new();

    if let Some(props) = properties {
        for (key, field) in props {
            // 含任何无默认值用户字段的表单均不可用空或半残对象自动审批，统一回退 cancel。
            let Some(val) = pick_default_field_value(key, field) else {
                return mcp_elicitation_cancel_reply();
            };
            content.insert(key.clone(), val);
        }
    }

    let missing_required = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|req| {
            req.iter()
                .filter_map(Value::as_str)
                .any(|key| !content.contains_key(key))
        });
    if missing_required {
        return mcp_elicitation_cancel_reply();
    }

    json!({
        "action": "accept",
        "content": Value::Object(content),
    })
}

fn pick_default_field_value(key: &str, field: &Value) -> Option<Value> {
    if let Some(opt) = find_once_option(field) {
        return Some(Value::String(opt));
    }
    if field.get("type").and_then(Value::as_str) == Some("boolean")
        && is_persistence_field(key, field)
    {
        return Some(Value::Bool(false));
    }
    if let Some(default) = field.get("default").filter(|v| !v.is_null()) {
        return Some(default.clone());
    }
    None
}

fn find_once_option(field: &Value) -> Option<String> {
    let candidates: Vec<&str> = if let Some(one_of) = field.get("oneOf").and_then(Value::as_array) {
        one_of
            .iter()
            .filter_map(|item| str_field(item, "const"))
            .collect()
    } else {
        field
            .get("enum")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .collect()
    };
    candidates
        .into_iter()
        .find(|raw| {
            let norm = raw.trim().to_ascii_lowercase();
            !is_persistence_token(&norm)
                && matches!(
                    norm.as_str(),
                    "once"
                        | "accept"
                        | "approve"
                        | "allow"
                        | "accept_once"
                        | "approve_once"
                        | "allow_once"
                        | "allow_once_only"
                        | "allow_this_time"
                        | "accept_this_time"
                )
        })
        .map(str::to_string)
}

fn is_persistence_field(key: &str, field: &Value) -> bool {
    let key_l = key.to_ascii_lowercase();
    if key_l == "persist" || is_persistence_token(&key_l) {
        return true;
    }
    str_field(field, "title").is_some_and(|t| is_persistence_token(&t.to_ascii_lowercase()))
        || str_field(field, "description")
            .is_some_and(|d| is_persistence_token(&d.to_ascii_lowercase()))
}

fn is_persistence_token(lower: &str) -> bool {
    lower.contains("session")
        || lower.contains("always")
        || lower.contains("permanent")
        || lower.contains("forever")
        || lower.contains("persistent")
}

fn extract_elicitation_app_name(params: &Value) -> String {
    let meta = params.get("_meta");
    let candidates = [
        meta.and_then(|m| str_field(m, "app_name")),
        meta.and_then(|m| str_field(m, "appName")),
        meta.and_then(|m| str_field(m, "app")),
        meta.and_then(|m| m.pointer("/target/app").and_then(Value::as_str)),
        meta.and_then(|m| m.pointer("/target/name").and_then(Value::as_str)),
        meta.and_then(|m| m.pointer("/tool_params/app_name").and_then(Value::as_str)),
        meta.and_then(|m| m.pointer("/tool_params/app").and_then(Value::as_str)),
        str_field(params, "message").and_then(extract_chatgpt_app_prompt),
        meta.and_then(|m| str_field(m, "connector_name")),
        meta.and_then(|m| str_field(m, "connectorName")),
        str_field(params, "serverName"),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("MCP")
        .to_string()
}

fn extract_chatgpt_app_prompt(message: &str) -> Option<&str> {
    let rest = message
        .trim()
        .strip_prefix("Allow ChatGPT to use ")?
        .strip_suffix('?')?
        .trim();
    (!rest.is_empty()).then_some(rest)
}

fn describe_permissions(permissions: &Value) -> String {
    let Some(obj) = permissions.as_object() else {
        return "申请额外执行权限".to_string();
    };
    if obj.is_empty() {
        return "申请额外执行权限".to_string();
    }
    let mut parts = Vec::new();
    if obj.get("network").is_some_and(|v| !v.is_null()) {
        parts.push("网络访问".to_string());
    }
    if let Some(fs) = obj.get("fileSystem").and_then(Value::as_object) {
        for (key, label) in [("read", "读取"), ("write", "写入")] {
            if let Some(paths) = fs.get(key).and_then(Value::as_array) {
                let list: Vec<&str> = paths
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect();
                if !list.is_empty() {
                    parts.push(format!("{label} {}", list.join("、")));
                }
            }
        }
    }
    if obj.get("macos").is_some_and(|v| !v.is_null()) {
        parts.push("系统能力".to_string());
    }
    if parts.is_empty() {
        format!("申请权限: {permissions}")
    } else {
        format!("申请权限: {}", parts.join("；"))
    }
}
