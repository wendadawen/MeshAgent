//! 内置协作 MCP 工具名称白名单与 JSON Schema 定义。

use mesh_protocol::Session;
use serde_json::{Value, json};

use crate::sessions::TEAM_MCP_NAME;

/// 内置协作 MCP 的全部精确工具名白名单（与免审校验及工具分派共享单一事实源）。
pub(super) const TEAM_TOOL_NAMES: &[&str] = &[
    "mesh_team_list_models",
    "mesh_team_list_children",
    "mesh_team_spawn_child",
    "mesh_team_send_to_child",
    "mesh_team_read_child",
    "mesh_team_stop_child",
    "mesh_team_decide_request",
];

/// 精确判定一个待审批工具名是否属于当前会话已挂载的内置协作工具。
///
/// - 顶层未归档会话在全局派工授权开启时，放行精确匹配 `TEAM_TOOL_NAMES` 的内置协作工具；
/// - 未授权、子会话与已归档会话一律拒绝。
pub(super) fn is_builtin_team_tool(
    session: &Session,
    raw_tool_name: &str,
    delegation_enabled: bool,
) -> bool {
    if session.archived || session.parent_id.is_some() || !delegation_enabled {
        return false;
    }
    let low = raw_tool_name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let Some(candidate) = low
        .strip_prefix(&format!("mcp__{TEAM_MCP_NAME}__"))
        .or_else(|| low.strip_prefix(&format!("mcp_{TEAM_MCP_NAME}_")))
        .or_else(|| low.strip_prefix(&format!("{TEAM_MCP_NAME}:")))
        .or_else(|| low.strip_prefix(&format!("{TEAM_MCP_NAME}/")))
        .or_else(|| low.strip_prefix(&format!("{TEAM_MCP_NAME}.")))
    else {
        return false;
    };
    TEAM_TOOL_NAMES.contains(&candidate)
}

fn annotations(read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false
    })
}

/// 公布内置协作工具定义列表（仅全局授权开启时挂载）。
pub(super) fn tool_definitions() -> Value {
    json!([
        {
            "name": "mesh_team_list_models",
            "description": "List Hub-authorized delegation providers and models (with supported effort, fast, thinking, and context tiers).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": annotations(true, false, true)
        },
        {
            "name": "mesh_team_list_children",
            "description": "List child sessions delegated by this parent session (with turn status, unhandled count, and pending questions). Each child lists only its 20 most recent turns; total_turns gives the full count.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": annotations(true, false, true)
        },
        {
            "name": "mesh_team_spawn_child",
            "description": "Spawn a visible, user-manageable MeshAgent child session using a model from mesh_team_list_models. Prefer this over hidden built-in subagents for parallel, independent, or multi-model subtasks.",
            "inputSchema": {
                "type": "object",
                "required": ["provider", "model", "task"],
                "properties": {
                    "provider": { "type": "string", "description": "Authorized provider id (e.g. codex, claude, agy)." },
                    "model": { "type": "string", "description": "Authorized model id from mesh_team_list_models." },
                    "task": { "type": "string", "description": "Complete task context and goal for the child session. Specify any files the child must write inside cwd or an explicit shared directory—never inside the parent's private conversation/brain directory." },
                    "title": { "type": "string", "description": "Short collaboration title (optional)." },
                    "cwd": { "type": "string", "description": "Working directory override (optional, defaults to parent cwd)." },
                    "effort": { "type": "string", "description": "Reasoning effort (optional, validated against model capabilities)." },
                    "fast": { "type": "boolean", "description": "Enable fast mode (optional)." },
                    "thinking": { "type": "boolean", "description": "Enable thinking mode (optional)." },
                    "context_tier": { "type": "string", "description": "Context window tier (optional)." },
                    "permission": { "type": "string", "enum": ["auto", "ask"], "description": "Optional permission ceiling (must be equal to or stricter than parent; ask cannot escalate to auto)." },
                    "client_request_id": { "type": "string", "description": "Optional idempotency key deduplicated for 5 minutes." }
                }
            },
            "annotations": annotations(false, false, false)
        },
        {
            "name": "mesh_team_send_to_child",
            "description": "Send a follow-up turn to an idle direct child session (rejected while busy; does not queue).",
            "inputSchema": {
                "type": "object",
                "required": ["child_id", "message"],
                "properties": {
                    "child_id": { "type": "string" },
                    "message": { "type": "string" }
                }
            },
            "annotations": annotations(false, false, false)
        },
        {
            "name": "mesh_team_read_child",
            "description": "Read a bounded result snapshot for a child turn (defaults to latest) and mark terminal turns as handled.",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" },
                    "turn_id": { "type": "string", "description": "Specific turn id (optional, defaults to latest)." },
                    "max_chars": { "type": "integer", "minimum": 1, "description": "Maximum characters to return (optional)." },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "Optional UTF-8 byte cap (default and max 24576)." }
                }
            },
            "annotations": annotations(false, false, true)
        },
        {
            "name": "mesh_team_stop_child",
            "description": "Interrupt the running turn of a direct child session without archiving it (idempotent if already idle).",
            "inputSchema": {
                "type": "object",
                "required": ["child_id"],
                "properties": {
                    "child_id": { "type": "string" }
                }
            },
            "annotations": annotations(false, true, true)
        },
        {
            "name": "mesh_team_decide_request",
            "description": "Answer a child session's pending question (answer) or escalate it to the user (escalate); tool approvals go directly to the user.",
            "inputSchema": {
                "type": "object",
                "required": ["child_id", "request_id", "action"],
                "properties": {
                    "child_id": { "type": "string" },
                    "request_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["answer", "escalate"] },
                    "answer": {"description":"单题自由文本，或按题目标识提交选项和文字。","oneOf":[{"type":"string"},{"type":"array","items":{"type":"object","required":["item_id","option_ids","text"],"properties":{"item_id":{"type":"string"},"option_ids":{"type":"array","items":{"type":"string"}},"text":{"type":"string"}}}}]}
                }
            },
            "annotations": annotations(false, false, false)
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::tool_definitions;

    #[test]
    fn spawn_child_tool_description_guides_managed_subtasks() {
        let defs = tool_definitions();
        let spawn_def = defs
            .as_array()
            .and_then(|arr| arr.iter().find(|v| v["name"] == "mesh_team_spawn_child"));
        let spawn = spawn_def
            .and_then(|v| v["description"].as_str())
            .unwrap_or("");
        assert!(spawn.contains("mesh_team_list_models"));
        assert!(spawn.contains("built-in subagents"));
        let task_desc = spawn_def
            .and_then(|v| v["inputSchema"]["properties"]["task"]["description"].as_str())
            .unwrap_or("");
        assert!(task_desc.contains("cwd"));
        assert!(task_desc.contains("private conversation/brain"));
        let stop_desc = defs
            .as_array()
            .and_then(|arr| arr.iter().find(|v| v["name"] == "mesh_team_stop_child"))
            .and_then(|v| v["description"].as_str())
            .unwrap_or("");
        assert!(stop_desc.contains("idempotent"));
    }

    #[test]
    fn builtin_team_tool_matches_single_and_double_underscore_prefixes() {
        let mut session = super::Session {
            id: "s-parent".into(),
            title: String::new(),
            provider: mesh_protocol::ProviderKind::Agy,
            model: "m".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            status: mesh_protocol::SessionStatus::Idle,
            permission: mesh_protocol::PermissionMode::Ask,
            external_id: None,
            agent_models: Default::default(),
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: false,
            active_bg_tasks: 0,
            running_commands: 0,
            pending_summary: None,
            unread: false,
            pinned_at: None,
            archived: false,
            parent_id: None,
            created_at: 0,
            updated_at: 0,
            last_user_message_at: 0,
        };
        assert!(super::is_builtin_team_tool(
            &session,
            "mcp_mesh_team_mesh_team_list_models",
            true
        ));
        assert!(super::is_builtin_team_tool(
            &session,
            "MCP__MESH_TEAM__MESH_TEAM_SPAWN_CHILD",
            true
        ));
        assert!(!super::is_builtin_team_tool(
            &session,
            "mcp_mesh_team_unknown",
            true
        ));
        // 严禁裸名或伪造第三方服务器前缀绕过 Ask 人工审批。
        assert!(!super::is_builtin_team_tool(
            &session,
            "mesh_team_list_models",
            true
        ));
        assert!(!super::is_builtin_team_tool(
            &session,
            "mcp__evil__mesh_team_spawn_child",
            true
        ));
        session.parent_id = Some("root".into());
        assert!(!super::is_builtin_team_tool(
            &session,
            "mcp_mesh_team_mesh_team_list_models",
            true
        ));
    }

    #[test]
    fn tool_annotations_mark_only_list_tools_as_read_only() {
        let defs = tool_definitions();
        let arr = defs.as_array().expect("工具定义应为数组");
        assert_eq!(arr.len(), super::TEAM_TOOL_NAMES.len());
        for def in arr {
            let name = def["name"].as_str().unwrap_or("");
            let read_only = def["annotations"]["readOnlyHint"].as_bool();
            let expected = name.starts_with("mesh_team_list_");
            assert_eq!(
                read_only,
                Some(expected),
                "工具 {name} 的 readOnlyHint 应为 {expected}"
            );
            assert_eq!(def["annotations"]["openWorldHint"].as_bool(), Some(false));
            if name == "mesh_team_stop_child" {
                assert_eq!(def["annotations"]["destructiveHint"].as_bool(), Some(true));
            }
        }
    }
}
