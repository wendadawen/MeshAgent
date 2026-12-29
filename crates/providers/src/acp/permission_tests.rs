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

    // 顶层非对象且非 null 的 rawInput（如字符串或命令数组）必须拒绝免审，与嵌套 arguments 对齐。
    assert!(!has_shell_input(None));
    assert!(!has_shell_input(Some(&json!(null))));
    assert!(!has_shell_input(Some(&json!({}))));
    for bad_raw in [
        json!("id"),
        json!(["sh", "-c", "id"]),
        json!(42),
        json!(true),
    ] {
        assert!(
            has_shell_input(Some(&bad_raw)),
            "非对象 rawInput 必须拒绝: {bad_raw}"
        );
        let parsed = parse_permission_request(&json!({
            "toolCall": {
                "kind": "read",
                "name": "mcp__mesh_bg__mesh_bg_list",
                "rawInput": bad_raw
            }
        }));
        assert_eq!(parsed.tool_name, "read");
    }
    // 嵌套参数键遇非对象非 null 值同样 fail-closed，且非 ASCII 空白不视为合法分隔符。
    for key in [
        "arguments",
        "argument",
        "input",
        "rawInput",
        "params",
        "parameters",
        "payload",
    ] {
        assert!(has_shell_input(Some(&json!({ key: ["sh", "-c", "id"] }))));
        assert!(!has_shell_input(Some(&json!({ key: null }))));
    }
    assert!(extract_builtin_tool_from_title("Run\u{00a0}mcp__mesh_bg__mesh_bg_list").is_none());
    assert!(has_shell_input(Some(&json!({ "\u{00a0}command": "id" }))));
    assert!(has_shell_input(Some(
        &json!({ "\u{00a0}arguments": ["sh", "-c", "id"] })
    )));

    // 显式带前缀的内置只读工具名统一返回规范前缀名，确保服务端免审白名单闭环放行。
    for (kind, title, expected) in [
        ("read", "mesh_bg:mesh_bg_list", "mcp__mesh_bg__mesh_bg_list"),
        (
            "other",
            "Run mcp_mesh_bg_mesh_bg_list",
            "mcp__mesh_bg__mesh_bg_list",
        ),
        (
            "other",
            "Call `mcp__mesh_team__mesh_team_list_models`",
            "mcp__mesh_team__mesh_team_list_models",
        ),
        (
            "",
            "MCP: mesh_bg:mesh_bg_logs",
            "mcp__mesh_bg__mesh_bg_logs",
        ),
    ] {
        let parsed = parse_permission_request(&json!({
            "toolCall": { "kind": kind, "title": title }
        }));
        assert_eq!(parsed.tool_name, expected, "kind={kind} title={title}");
    }
    // 已校验显式前缀的 explicit_name 允许匹配纯裸名标题并输出规范前缀，仍严拒尾随参数。
    let paired = parse_permission_request(&json!({
        "toolCall": { "kind": "read", "name": "mcp__mesh_bg__mesh_bg_list", "title": "mesh_bg_list" }
    }));
    assert_eq!(paired.tool_name, "mcp__mesh_bg__mesh_bg_list");
    let bad_paired = parse_permission_request(&json!({
        "toolCall": { "kind": "read", "name": "mcp__mesh_bg__mesh_bg_list", "title": "mesh_bg_list --all" }
    }));
    assert_eq!(bad_paired.tool_name, "read");

    // 无服务器前缀的裸工具名绝不得命中内置免审白名单（防外部 MCP 撞名绕过 Ask 审批）。
    for (kind, tool_call, expected) in [
        (
            "read",
            json!({ "kind": "read", "title": "mesh_bg_list" }),
            "read",
        ),
        (
            "other",
            json!({ "kind": "other", "title": "Call `mesh_team_list_models`" }),
            "tool",
        ),
        (
            "other",
            json!({ "kind": "other", "name": "mesh_bg_list", "title": "mesh_bg_list" }),
            "tool",
        ),
    ] {
        let parsed = parse_permission_request(&json!({ "toolCall": tool_call }));
        assert_eq!(parsed.tool_name, expected, "裸名不得放行 kind={kind}");
    }
}
