//! 协作 MCP 防呆与兜底上报回归测试：幂等去重、权限收窄、瞬时失败退避重试与停机/探测失败防误上报。

use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind};
use serde_json::json;

use super::{
    err, make_harness, spawn_mock_child, wait_question_request, wait_session_ev, wait_turn_finished,
};

use crate::team::events_wake::{
    escalate_pending_questions, escalate_unauthorized_pending_questions, on_agent_switched,
};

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

// 先取得真实请求，再由用例显式选择首次上报时机，避免事件循环抢在注入故障前上报。
async fn manual_escalation_harness() -> Result<super::TeamHarness, String> {
    let hub = super::TestHub::with_mock("escalation").await?;
    let coord = super::make_manual_coordinator(&hub, Duration::from_millis(25)).await?;
    Ok(super::TeamHarness { hub, coord })
}

#[tokio::test]
async fn escalation_timer_retries_after_transient_failure_and_cleans_notified() -> Result<(), String>
{
    let h = manual_escalation_harness().await?;
    let parent = h.create_parent("重试父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) = spawn_mock_child(&h.coord, &parent.id, "重试子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    crate::util::lock_unpoisoned(&h.coord.questions).fail_escalate_remaining = 1;
    h.coord.track_question(&q_key);
    h.coord.mark_notified(&q_key);
    // 首次上报失败后仍保留同一问题，等待下一次重试。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if crate::util::lock_unpoisoned(&h.coord.questions)
            .pending
            .get(&q_key)
            .is_some_and(|d| d.attempts == 1 && d.notified)
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("首次上报失败后未见重试".into());
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        crate::util::lock_unpoisoned(&h.coord.questions).fail_escalate_remaining,
        0
    );
    assert!(
        crate::util::lock_unpoisoned(&h.coord.questions)
            .pending
            .get(&q_key)
            .is_some_and(|d| d.notified)
    );

    // 重试成功后应自动清掉登记的提问。
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let done = {
            let qs = crate::util::lock_unpoisoned(&h.coord.questions);
            !qs.pending.contains_key(&q_key)
        };
        if done {
            break;
        }
        if tokio::time::Instant::now() >= cleanup_deadline {
            return Err("上报成功后去重键与定时器占位未清理".into());
        }
        tokio::task::yield_now().await;
    }
    h.coord.shutdown();
    h.hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stopping_skips_arming_and_probe_failure_defers_unauthorized_escalation()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(90)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("探测父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) = spawn_mock_child(&h.coord, &parent.id, "探测子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    // 1. 加入一个未注册厂商（Codex）触发 `delegated_models_with_probe_state` 返回 `probe_failed = true`，
    // 同时移除 Mock 授权：此时存在瞬时探测失败，两条路径均不得提前上报人工。
    let mut map = std::collections::BTreeMap::new();
    map.insert(ProviderKind::Codex, vec!["missing-model".into()]);
    h.hub.set_delegated(map).await?;
    escalate_unauthorized_pending_questions(&h.coord).await;
    on_agent_switched(&h.coord, &child_id).await;
    assert_eq!(
        h.hub
            .manager
            .list_collab_pending_questions(Some(&parent.id))
            .await
            .len(),
        1
    );

    // 2. 停机后不再登记提问。
    h.coord.shutdown();
    assert!(h.coord.track_question(&q_key).is_none());
    assert!(
        !crate::util::lock_unpoisoned(&h.coord.questions)
            .pending
            .contains_key(&q_key)
    );

    h.hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn immediate_escalate_failure_rearms_backoff_timer_and_recovers() -> Result<(), String> {
    let h = manual_escalation_harness().await?;
    let parent = h.create_parent("立即上报父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) =
        spawn_mock_child(&h.coord, &parent.id, "立即上报子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    crate::util::lock_unpoisoned(&h.coord.questions).fail_escalate_remaining = 1;
    escalate_pending_questions(&h.coord, Some(&parent.id)).await;
    // 立即上报失败后必须已挂上退避重试定时器，不能丢成无人看管。
    assert!(
        crate::util::lock_unpoisoned(&h.coord.questions)
            .pending
            .contains_key(&q_key)
    );
    assert_eq!(
        crate::util::lock_unpoisoned(&h.coord.questions).fail_escalate_remaining,
        0
    );

    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !crate::util::lock_unpoisoned(&h.coord.questions)
            .pending
            .contains_key(&q_key)
        {
            break;
        }
        if tokio::time::Instant::now() >= cleanup_deadline {
            return Err("立即上报重试成功后定时器占位未清理".into());
        }
        tokio::task::yield_now().await;
    }
    h.coord.shutdown();
    h.hub.manager.shutdown_all().await;
    Ok(())
}
