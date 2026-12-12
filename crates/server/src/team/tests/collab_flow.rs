//! 协作轮次核心行为回归：4 项 8 轮主动处理 0 次唤醒、未处理合并 1 次、用户直聊边界、脱离截点隔离与大批量提示词防截断。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, PermissionMode, ProviderKind, TurnKind};
use mesh_providers::{MockDriver, ProviderRegistry};
use serde_json::{Value, json};

use super::{
    count_parent_system_turns, create_parent, make_harness, set_delegated_models, spawn_mock_child,
    wait_session_ev,
};
use crate::sessions::{PendingCollabTurn, SessionManager};
use crate::storage::Store;
use crate::team::TeamCoordinator;
use crate::team::events::format_collab_continue_batch;

async fn run_four_children_eight_rounds(
    coord: &Arc<TeamCoordinator>,
    rx: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
    parent_id: &str,
    read_actively: bool,
) -> Result<Vec<(String, String, String)>, String> {
    let mut records = Vec::with_capacity(4);
    for idx in 1..=4 {
        let tag1 = format!("c{idx}-r1-payload");
        let (cid, t1) = spawn_mock_child(coord, parent_id, &format!("子任务{idx}"), &tag1).await?;
        wait_session_ev(
            rx,
            &cid,
            |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &t1),
        )
        .await?;
        if read_actively {
            let r1: Value = serde_json::from_str(
                &coord
                    .call_tool(
                        parent_id,
                        "mesh_team_read_child",
                        &json!({ "child_id": cid, "turn_id": t1 }),
                    )
                    .await?,
            )
            .map_err(|e| e.to_string())?;
            assert_eq!(r1["handled"], true);
            assert!(r1["text"].as_str().unwrap_or("").contains(&tag1));
        }

        let tag2 = format!("c{idx}-r2-payload");
        let sent2: Value = serde_json::from_str(
            &coord
                .call_tool(
                    parent_id,
                    "mesh_team_send_to_child",
                    &json!({ "child_id": cid, "message": tag2 }),
                )
                .await?,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(sent2["round"], 2);
        let t2 = sent2["turn_id"]
            .as_str()
            .ok_or("缺少第 2 轮 turn_id")?
            .to_owned();
        wait_session_ev(
            rx,
            &cid,
            |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &t2),
        )
        .await?;
        if read_actively {
            let r2: Value = serde_json::from_str(
                &coord
                    .call_tool(
                        parent_id,
                        "mesh_team_read_child",
                        &json!({ "child_id": cid, "turn_id": t2 }),
                    )
                    .await?,
            )
            .map_err(|e| e.to_string())?;
            assert_eq!(r2["handled"], true);
            assert!(r2["text"].as_str().unwrap_or("").contains(&tag2));
        }
        records.push((cid, t1, t2));
    }
    Ok(records)
}

#[tokio::test]
async fn four_children_eight_rounds_actively_read_triggers_zero_wakeups() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "主动读取4x2父会话",
        PermissionMode::Auto,
        None,
    )
    .await?;

    // 用可控的提问门控让父会话保持忙碌，期间 4 个子会话各完成 2 轮（共 8 轮），父主动逐轮读取处理。
    sessions
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let gate_ev = wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let gate_id = match gate_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期父会话门控提问".into()),
    };

    let records = run_four_children_eight_rounds(&coord, &mut rx, &parent.id, true).await?;
    assert_eq!(records.len(), 4);

    // 放行父会话主轮结束回到空闲：全部 8 轮均已主动处理，不得产生任何自动唤醒或聊天消息注入。
    sessions
        .respond_question(&parent.id, &gate_id, "放行完成")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let sys_turns =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "active-read-barrier").await?;
    assert_eq!(sys_turns, 0, "4 项 8 轮全部主动读取后，父空闲不得再唤醒");

    let detail = sessions
        .get_session_detail(&parent.id, None, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    let user_msgs = detail
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count();
    assert_eq!(
        user_msgs, 2,
        "不应把协作完工写入 UserMessage（仅 2 条真实用户消息）"
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn four_children_eight_rounds_unhandled_merges_into_single_continue() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "合并续跑4x2父会话",
        PermissionMode::Auto,
        None,
    )
    .await?;

    // 父会话忙碌期间 4 项 8 轮全部完成且未主动读取，不写入 system_queue 或 UserMessage。
    sessions
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let gate_ev = wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let gate_id = match gate_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期父会话门控提问".into()),
    };

    let records = run_four_children_eight_rounds(&coord, &mut rx, &parent.id, false).await?;
    let listed: Value = serde_json::from_str(
        &coord
            .call_tool(&parent.id, "mesh_team_list_children", &json!({}))
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let children = listed["children"].as_array().ok_or("缺少 children")?;
    assert_eq!(children.len(), 4);
    assert_eq!(
        children
            .iter()
            .map(|c| c["unhandled_count"].as_u64().unwrap_or(0))
            .sum::<u64>(),
        8,
        "合并前应统计到 4 项共 8 轮未处理"
    );

    // 放行父主轮结束后应触发且仅触发 1 次合并系统续跑，告知全部 4 项 8 轮及获取方式。
    sessions
        .respond_question(&parent.id, &gate_id, "放行合并")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    let mut continue_echo = String::new();
    loop {
        let ev = wait_session_ev(&mut rx, &parent.id, |ev| {
            matches!(ev, Event::TextDelta { .. } | Event::TurnFinished { .. })
        })
        .await?;
        match ev.event {
            Event::TextDelta { text } => continue_echo.push_str(&text),
            Event::TurnFinished { ok: true, .. } => break,
            other => return Err(format!("续跑意外事件: {other:?}")),
        }
    }
    assert!(continue_echo.contains("mesh_team_read_child"));
    for (cid, t1, t2) in &records {
        assert!(continue_echo.contains(cid), "续跑缺少 child_id={cid}");
        assert!(continue_echo.contains(t1), "续跑缺少第 1 轮 turn_id={t1}");
        assert!(continue_echo.contains(t2), "续跑缺少第 2 轮 turn_id={t2}");
    }

    // 紧跟一条同步屏障消息：确认总计仅唤醒 1 次，绝不重复注入。
    let sys_turns =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "merge-barrier").await?;
    assert_eq!(sys_turns, 1, "4 项 8 轮未处理必须且只能合并续跑 1 次");

    let detail = sessions
        .get_session_detail(&parent.id, None, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    let user_msgs = detail
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count();
    assert_eq!(user_msgs, 2, "协作自动续跑不得写入 UserMessage");

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn direct_user_chat_and_detach_cutoff_isolation() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &work_dir,
        "直聊与脱离隔离父会话",
        PermissionMode::Auto,
        None,
    )
    .await?;

    // 1. 派发第 1 轮并读取标记已处理。
    let (child_id, turn1) =
        spawn_mock_child(&coord, &parent.id, "子隔离", "before-detach-r1").await?;
    let r1_fin = wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &turn1),
    )
    .await?;
    let cutoff = r1_fin.seq;
    // 等自动续跑或主动读完，记录当前父系统续跑数。
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": child_id, "turn_id": turn1 }),
        )
        .await?;
    let base_sys =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "base-barrier").await?;

    // 2. 用户直接向子会话发普通对话与提问：不唤醒父会话、不进入 mesh_team_read_child、提问直达人工。
    sessions
        .send_message(&child_id, "USER_DIRECT_SECRET", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let after_direct_sys =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "direct-barrier").await?;
    assert_eq!(after_direct_sys, base_sys, "用户直聊子会话不得唤醒父会话");

    let read_after_direct: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({ "child_id": child_id }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert!(
        !read_after_direct["text"]
            .as_str()
            .unwrap_or("")
            .contains("USER_DIRECT_SECRET"),
        "mesh_team_read_child 不得泄露用户直聊内容"
    );

    // 用户直聊提问时 awaiting_parent 必须为 false，且运行中父续派明确报忙。
    sessions
        .send_message(&child_id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let dq_ev = wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let dq = match dq_ev.event {
        Event::QuestionRequested { request } => request,
        _ => return Err("预期 QuestionRequested".into()),
    };
    assert!(!dq.awaiting_parent, "用户直聊子会话的提问必须直达人工");
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child_id, "message": "busy-during-direct" }),
            )
            .await
            .is_err(),
        "用户直聊运行中，父续派必须明确拒绝"
    );
    sessions
        .respond_question(&child_id, &dq.id, "人工回答直聊")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 3. 脱离截点隔离：在截点脱离并模拟重载后，子会话继续产生新对话，旧父只读不得越界且不可派发/停止。
    store
        .detach_collab_child(&parent.id, &child_id, cutoff, 9_999)
        .await
        .map_err(|e| e.to_string())?;
    coord.shutdown();
    sessions.shutdown_all().await;

    let mut providers2 = ProviderRegistry::new();
    providers2.register(Arc::new(MockDriver::new()));
    let sessions2 = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers2),
        base.join("data"),
    ));
    let coord2 = TeamCoordinator::start_with_escalation_timeout(
        Arc::clone(&sessions2),
        base.join("data"),
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut rx2 = sessions2.subscribe();

    sessions2
        .send_message(&child_id, "SECRET_AFTER_DETACH", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx2, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let detached_read: Value = serde_json::from_str(
        &coord2
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({ "child_id": child_id, "turn_id": turn1 }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(detached_read["detached"], true);
    let body = detached_read["text"].as_str().unwrap_or("");
    assert!(body.contains("before-detach-r1"));
    assert!(
        !body.contains("SECRET_AFTER_DETACH"),
        "旧父查看绝不得越过脱离截点读取新内容"
    );
    assert!(
        coord2
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child_id, "message": "after-detach-denied" }),
            )
            .await
            .is_err()
    );
    assert!(
        coord2
            .call_tool(
                &parent.id,
                "mesh_team_stop_child",
                &json!({ "child_id": child_id }),
            )
            .await
            .is_err()
    );

    coord2.shutdown();
    sessions2.shutdown_all().await;
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[test]
fn continue_prompt_scales_without_truncation_dropping_tasks() {
    let mut pending = Vec::new();
    let long_title = "超长标题".repeat(120);
    let long_error = "错误详情".repeat(120);
    for c in 0..20 {
        for r in 1..=10 {
            pending.push(PendingCollabTurn {
                child_title: long_title.clone(),
                turn: CollabTurn {
                    turn_id: format!("turn-{c:02}-{r:02}"),
                    parent_id: "p1".into(),
                    child_id: format!("child-{c:02}"),
                    round: r,
                    status: if r == 10 {
                        CollabTurnStatus::Error
                    } else {
                        CollabTurnStatus::Done
                    },
                    start_seq: Some(1),
                    end_seq: Some(2),
                    summary: None,
                    error: (r == 10).then(|| long_error.clone()),
                    handled_at: None,
                    created_at: 1,
                    finished_at: Some(2),
                },
            });
        }
    }
    let (prompt, delivered) = format_collab_continue_batch(&pending);
    assert_eq!(delivered.len(), 200);
    assert!(
        prompt.chars().count() <= 16_000,
        "合并续跑提示词超长将被会话层截断: {}",
        prompt.chars().count()
    );
    assert!(prompt.contains("mesh_team_read_child"));
    for c in 0..20 {
        assert!(
            prompt.contains(&format!("child-{c:02}")),
            "缺少有效子任务 child-{c:02}"
        );
    }
    assert!(prompt.contains("turn-19-10"), "尾部有效轮次不得因截断丢失");
}
