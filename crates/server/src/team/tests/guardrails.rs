//! 协作 MCP 防呆测试：`next` 防轮询提示、`client_request_id` 幂等去重、权限只降不升、UTF-8 字节上限。

use std::time::Duration;

use mesh_protocol::PermissionMode;
use serde_json::json;

use super::{err, make_harness, wait_turn_finished};

#[tokio::test]
async fn spawn_and_send_include_next_hint_and_deduplicate_request_id() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    let spawn_args = json!({
        "provider": "mock",
        "model": "mock-fast",
        "task": "你好世界测试任务",
        "client_request_id": "req-spawn-1",
    });
    let first = h
        .call_json(&parent.id, "mesh_team_spawn_child", &spawn_args)
        .await?;
    let child_id = first["child_id"]
        .as_str()
        .ok_or("缺少 child_id")?
        .to_owned();
    assert!(
        first["next"]
            .as_str()
            .is_some_and(|s| s.contains("Do not poll")),
        "spawn_child 应附带防轮询 next 指令"
    );
    assert!(first.get("deduplicated").is_none());

    // 重试携带相同 client_request_id 时直接回放，不重复创建第二个子会话。
    let dup = h
        .call_json(&parent.id, "mesh_team_spawn_child", &spawn_args)
        .await?;
    assert_eq!(dup["child_id"], child_id);
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(
        h.manager
            .list_collab_children(&parent.id)
            .await
            .map_err(err)?
            .len(),
        1
    );

    wait_turn_finished(&mut rx, &child_id, None).await?;

    // 续聊返回也附带防轮询 next 指令，读取结果受 UTF-8 字节上限约束。
    let long_cn = "中文输出".repeat(30);
    let sent = h
        .call_json(
            &parent.id,
            "mesh_team_send_to_child",
            &json!({ "child_id": child_id, "message": long_cn }),
        )
        .await?;
    assert!(
        sent["next"]
            .as_str()
            .is_some_and(|s| s.contains("Do not poll")),
        "send_to_child 应附带防轮询 next 指令"
    );
    wait_turn_finished(&mut rx, &child_id, None).await?;

    let read = h
        .call_json(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": child_id, "max_bytes": 20 }),
        )
        .await?;
    let text = read["text"].as_str().ok_or("缺少 text")?;
    assert!(text.len() <= 20, "返回字节数 {} 超过上限 20", text.len());
    assert_eq!(read["truncated"], true);
    Ok(())
}

#[tokio::test]
async fn spawn_child_narrows_permission_and_blocks_escalation() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let auto_parent = h.create_parent("Auto父", PermissionMode::Auto).await?;
    let ask_parent = h.create_parent("Ask父", PermissionMode::Ask).await?;

    // Auto 父会话允许向下收窄为 Ask 子会话。
    let narrowed = h
        .call_json(
            &auto_parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "受控任务",
                "permission": "ask",
            }),
        )
        .await?;
    assert_eq!(narrowed["permission"], "ask");
    let child_id = narrowed["child_id"].as_str().ok_or("缺少 child_id")?;
    assert_eq!(
        h.manager
            .get_session(child_id)
            .await
            .map_err(err)?
            .permission,
        PermissionMode::Ask
    );

    // Ask 父会话禁止提权创建 Auto 子会话，且不污染幂等缓存。
    let escalated = h
        .coord
        .call_tool(
            &ask_parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "越权任务",
                "permission": "auto",
                "client_request_id": "req-retry-ok",
            }),
        )
        .await;
    assert!(escalated.is_err(), "Ask 父会话必须拒绝创建 Auto 子会话");

    let fixed = h
        .call_json(
            &ask_parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "合法任务",
                "permission": "ask",
                "client_request_id": "req-retry-ok",
            }),
        )
        .await?;
    assert_eq!(fixed["permission"], "ask");
    assert!(fixed.get("deduplicated").is_none());

    // 非法权限取值必须显式报错。
    let invalid = h
        .coord
        .call_tool(
            &auto_parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "非法权限",
                "permission": "root",
            }),
        )
        .await;
    assert!(invalid.is_err());
    Ok(())
}
