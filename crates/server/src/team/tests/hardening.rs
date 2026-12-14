//! 协作加固：子会话列表只返回最近轮次、事件滞后后补挂唤醒、授权探测瞬时失败保留状态。

use std::collections::BTreeMap;
use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind};
use serde_json::{Value, json};

use super::question_lifecycle::{err, system_turn_count, wait_awaiting_question};
use super::{create_parent, make_harness, set_delegated_models, spawn_mock_child, wait_session_ev};
use crate::sessions::{CreateChildParams, CreateSessionParams, PendingCollabQuestion};
use crate::storage::Store;
use crate::team::events::{format_question_wake_prompt, recover_after_lag};

fn mock_models() -> BTreeMap<ProviderKind, Vec<String>> {
    BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".to_owned()])])
}

#[tokio::test]
async fn list_children_returns_only_recent_turns_with_total() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();

    let (child, _) = spawn_mock_child(&coord, &parent.id, "多轮子会话", "首轮").await?;
    let finished = |ev: &Event| matches!(ev, Event::TurnFinished { .. });
    wait_session_ev(&mut rx, &child, finished).await?;
    for round in 0..22 {
        let args = json!({ "child_id": child, "message": format!("第 {round} 轮") });
        // 上一轮刚结束时子会话可能还在收尾，短暂重试直至可派发。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Err(reason) = coord
            .call_tool(&parent.id, "mesh_team_send_to_child", &args)
            .await
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(reason);
            }
            tokio::task::yield_now().await;
        }
        wait_session_ev(&mut rx, &child, finished).await?;
    }

    let listed: Value = serde_json::from_str(
        &coord
            .call_tool(&parent.id, "mesh_team_list_children", &json!({}))
            .await?,
    )
    .map_err(err)?;
    let entry = &listed["children"][0];
    assert_eq!(entry["total_turns"], 23);
    let turns = entry["turns"].as_array().ok_or("缺少 turns")?;
    assert_eq!(turns.len(), 20, "每个子会话只返回最近 20 轮");
    assert_eq!(turns[0]["round"], 4);
    assert_eq!(turns[19]["round"], 23);
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn lag_recovery_rewakes_pending_question_that_was_never_notified() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();

    let (child, _) = spawn_mock_child(&coord, &parent.id, "提问子会话", "[ask_question]").await?;
    wait_awaiting_question(&mut rx, &child).await?;
    // 首次事件驱动的唤醒：父会话跑一轮系统回合。
    let parent_done = |ev: &Event| matches!(ev, Event::TurnFinished { ok: true, .. });
    wait_session_ev(&mut rx, &parent.id, parent_done).await?;
    assert_eq!(system_turn_count(&sessions, &parent.id).await?, 1);

    // 模拟事件订阅滞后丢失了通知：清空已唤醒记录，再按存储真源补挂。
    coord.notified_questions.lock().await.clear();
    recover_after_lag(&coord).await;
    wait_session_ev(&mut rx, &parent.id, parent_done).await?;
    assert_eq!(
        system_turn_count(&sessions, &parent.id).await?,
        2,
        "滞后补挂应对仍待决的提问重新唤醒父会话"
    );
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn refresh_keeps_previous_state_when_probe_gives_no_result() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    assert!(!coord.mcp_for_session(&parent).is_empty());

    // 授权改为一个未注册驱动的厂商：探测得不到结果，属瞬时失败，必须保留 mesh_team。
    let unprobed = BTreeMap::from([(ProviderKind::Codex, vec!["gpt-x".to_owned()])]);
    store
        .set_meta(
            "delegated_models",
            &serde_json::to_string(&unprobed).map_err(err)?,
        )
        .await
        .map_err(err)?;
    assert!(coord.refresh_delegation().await, "探测无结果时不得误拆授权");
    assert!(!coord.mcp_for_session(&parent).is_empty());

    // 真正撤销授权仍应关闭。
    store
        .set_meta("delegated_models", "{}")
        .await
        .map_err(err)?;
    assert!(!coord.refresh_delegation().await);
    assert!(coord.mcp_for_session(&parent).is_empty());
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[test]
fn question_wake_prompt_truncates_long_body_and_preserves_tail_instruction() {
    let long_prompt = format!("第一行\n{}\n结尾部分", "长".repeat(20_000));
    let item = PendingCollabQuestion {
        parent_id: "p1".into(),
        child_id: "c1".into(),
        child_title: "测试子会话".into(),
        request_id: "req-1".into(),
        prompt: long_prompt,
        deferred: false,
        created_at: 100,
    };
    let wake = format_question_wake_prompt(&item, 90);
    assert!(
        wake.chars().count() < 16_000,
        "唤醒提示不得触及 16k 截断上限"
    );
    assert!(wake.contains("第一行\n"), "应保留问题多行结构");
    assert!(
        wake.contains("mesh_team_decide_request") && wake.contains("90 秒内未处理将自动上报给人"),
        "末尾工具调用与超时指令必须完整保留: {wake}"
    );
}

#[tokio::test]
async fn spawn_child_resolves_relative_cwd_against_parent_and_stores_canonical()
-> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let sub = work.join("nested").join("pkg");
    tokio::fs::create_dir_all(&sub).await.map_err(err)?;
    let expected_canonical = tokio::fs::canonicalize(&sub)
        .await
        .map_err(err)?
        .to_string_lossy()
        .into_owned();

    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();
    let raw = coord
        .call_tool(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "测试相对目录",
                "cwd": "./nested/pkg"
            }),
        )
        .await?;
    let parsed: Value = serde_json::from_str(&raw).map_err(err)?;
    let child_id = parsed["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_session_ev(&mut rx, child_id, |ev| {
        matches!(ev, Event::TurnFinished { .. })
    })
    .await?;
    assert_eq!(parsed["cwd"].as_str(), Some(expected_canonical.as_str()));
    let stored = store
        .get_session(child_id)
        .await
        .map_err(err)?
        .ok_or("缺少子会话落盘记录")?;
    assert_eq!(stored.cwd.as_deref(), Some(expected_canonical.as_str()));

    // 相对路径逃逸到数据目录必须被拒。
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "越界目录",
                    "cwd": "../data"
                }),
            )
            .await
            .is_err()
    );

    // 无项目父会话传入相对路径必须拒绝，避免相对 Hub 进程工作目录解析。
    let no_proj = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("无项目父".into()),
            permission: Some(PermissionMode::Auto),
        })
        .await
        .map_err(err)?;
    assert!(
        coord
            .call_tool(
                &no_proj.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "无项目相对路径",
                    "cwd": "./nested"
                }),
            )
            .await
            .is_err()
    );
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn spawn_child_allows_over_64_completed_and_caps_concurrent_running_at_16()
-> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();

    // 1. 构造 64 个历史已完成子会话（空闲态 + Done 协作轮次），第 65 次 spawn 必须正常放行。
    for idx in 0..64 {
        let child = sessions
            .create_child_session(CreateChildParams {
                id: uuid::Uuid::new_v4().to_string(),
                parent_id: parent.id.clone(),
                title: format!("历史子{idx}"),
                provider: ProviderKind::Mock,
                model: "mock-fast".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: parent.cwd.clone(),
                permission: PermissionMode::Auto,
            })
            .await
            .map_err(err)?;
        store
            .upsert_collab_turn(&mesh_protocol::CollabTurn {
                turn_id: format!("hist-{idx}"),
                parent_id: parent.id.clone(),
                child_id: child.id,
                round: 1,
                status: mesh_protocol::CollabTurnStatus::Done,
                start_seq: Some(1),
                end_seq: Some(2),
                summary: None,
                error: None,
                handled_at: Some(10),
                created_at: 5,
                finished_at: Some(10),
            })
            .await
            .map_err(err)?;
    }
    let (child65, _) = spawn_mock_child(&coord, &parent.id, "第65子", "正常执行").await?;
    wait_session_ev(&mut rx, &child65, |ev| {
        matches!(ev, Event::TurnFinished { .. })
    })
    .await?;

    // 2. 同时拉起 16 个运行中/待提问（非终态）子会话，第 17 个必须被并发上限拦截，停掉 1 个后恢复可派发。
    let mut running_ids = Vec::new();
    for idx in 0..16 {
        let (cid, _) = spawn_mock_child(
            &coord,
            &parent.id,
            &format!("并发子{idx}"),
            "[ask_question]",
        )
        .await?;
        wait_awaiting_question(&mut rx, &cid).await?;
        running_ids.push(cid);
    }
    let cap_err = spawn_mock_child(&coord, &parent.id, "第17并发子", "应被拒")
        .await
        .err()
        .ok_or("第 17 个并发运行子会话应被拒绝")?;
    assert!(cap_err.contains("上限"), "应提示并发上限: {cap_err}");

    coord
        .call_tool(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": running_ids[0] }),
        )
        .await?;
    wait_session_ev(&mut rx, &running_ids[0], |ev| {
        matches!(ev, Event::TurnFinished { .. })
    })
    .await?;
    let (child17, _) = spawn_mock_child(&coord, &parent.id, "释放后第17子", "释放后放行").await?;
    wait_session_ev(&mut rx, &child17, |ev| {
        matches!(ev, Event::TurnFinished { .. })
    })
    .await?;

    sessions.shutdown_all().await;
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
