//! 无编组会话只能申请查阅。权限由 Hub 端令牌约束，而不靠本地桥接自报的工具列表。
use super::*;
use crate::team::{HISTORY_TOOL, schema};

#[tokio::test]
async fn history_only_token_cannot_be_turned_into_a_team_token()
-> Result<(), Box<dyn std::error::Error>> {
    let (_, sessions, coord, _, _, base) = make_harness(Duration::from_secs(5)).await?;
    let mut session = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: None,
            permission: Some(PermissionMode::Auto),
            roster: None,
        })
        .await?;
    let bridge = coord.session_bridge(&session).pop().ok_or("缺少桥接")?;
    assert_eq!(bridge.name, "mesh_history");
    assert!(bridge.args.iter().any(|v| v == "--history-only"));
    let definitions = schema::tool_definitions(true);
    assert_eq!(definitions.as_array().ok_or("缺少工具")?.len(), 1);
    assert_eq!(definitions[0]["name"], HISTORY_TOOL);
    assert!(
        definitions[0]["inputSchema"]["properties"]
            .get("source_session_id")
            .is_none()
    );
    let path = bridge
        .args
        .windows(2)
        .find(|kv| kv[0] == "--token-file")
        .ok_or("缺少令牌")?;
    let token = std::fs::read_to_string(&path[1])?;
    assert_eq!(
        coord
            .resolve_parent_by_token(&token, HISTORY_TOOL)
            .as_deref(),
        Some(session.id.as_str())
    );
    for tool in [
        "mesh_team_list_children",
        "mesh_team_spawn_child",
        "mesh_team_decide_request",
    ] {
        assert!(coord.resolve_parent_by_token(&token, tool).is_none());
        assert!(
            coord
                .call_tool(&session.id, tool, &json!({}))
                .await
                .is_err()
        );
    }
    assert!(
        coord
            .call_tool(
                &session.id,
                HISTORY_TOOL,
                &json!({"reason":"要求", "source_session_id":"peer"})
            )
            .await
            .is_err()
    );
    let mut child = session.clone();
    child.parent_id = Some(session.id.clone());
    assert!(coord.session_bridge(&child).is_empty());
    assert!(!schema::is_builtin_team_tool(
        &child,
        "mcp__mesh_history__mesh_history_read"
    ));
    session.roster = mock_roster(1, None, 0);
    coord.revoke_stale_token(&session);
    assert!(
        coord
            .resolve_parent_by_token(&token, HISTORY_TOOL)
            .is_none()
    );
    coord.shutdown();
    std::fs::remove_dir_all(base)?;
    Ok(())
}
