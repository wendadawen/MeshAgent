//! 无全局派工授权的主会话只能手动申请查阅历史；权限由 Hub 端令牌约束，不可越权。
use std::collections::BTreeMap;

use super::*;
use crate::team::{HISTORY_TOOL, schema};

#[tokio::test]
async fn history_only_token_cannot_be_turned_into_a_team_token()
-> Result<(), Box<dyn std::error::Error>> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let session = create_parent(
        &sessions,
        &work_dir,
        "无授权主会话",
        PermissionMode::Auto,
        None,
    )
    .await?;

    let bridge = coord.mcp_for_session(&session).pop().ok_or("缺少桥接")?;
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
        "mesh_team_list_models",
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
                &json!({ "reason": "要求", "source_session_id": "peer" })
            )
            .await
            .is_err()
    );

    // 子会话绝不挂载任何桥接，且不免审历史查阅工具。
    let mut child = session.clone();
    child.parent_id = Some(session.id.clone());
    assert!(coord.mcp_for_session(&child).is_empty());
    assert!(!schema::is_builtin_team_tool(
        &child,
        "mcp__mesh_history__mesh_history_read",
        false
    ));

    // 开启全局派工授权并刷新后，旧 history_only 令牌立即吊销，随后换发 mesh_team 桥接。
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    assert!(
        coord
            .resolve_parent_by_token(&token, HISTORY_TOOL)
            .is_none()
    );
    let team_bridge = coord
        .mcp_for_session(&session)
        .pop()
        .ok_or("缺少总控桥接")?;
    assert_eq!(team_bridge.name, "mesh_team");
    assert!(!team_bridge.args.iter().any(|v| v == "--history-only"));

    coord.shutdown();
    std::fs::remove_dir_all(base)?;
    Ok(())
}
