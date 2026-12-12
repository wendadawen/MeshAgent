use std::time::{Duration, Instant};

use mesh_protocol::{ApprovalDecision, DecisionActor, Event, PermissionMode, ProviderKind};
use serde_json::json;

use super::{make_harness, mock_roster, wait_ev};
use crate::sessions::CreateSessionParams;
use crate::team::events::check_silent_children;

#[tokio::test]
async fn ask_approval_question_escalation_guard_and_watchdog() -> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_millis(250)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("审批与看门狗".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(4, Some(PermissionMode::Ask), 1)),
        })
        .await
        .map_err(|e| e.to_string())?;

    // 1. 子会话 Ask 审批：传错 action 不得杀死 250ms 升级定时器；升级后父会话无权再放行，仅人可批准。
    let r1: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "审批子", "task": "[need_approval] deploy" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child1 = r1["child_id"].as_str().unwrap_or("").to_owned();
    let ap_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(&e.event, Event::ApprovalRequested { request } if request.awaiting_parent)
    })
    .await?;
    let ap_id = match ap_ev.event {
        Event::ApprovalRequested { request } => request.id,
        _ => return Err("预期 ApprovalRequested".into()),
    };

    // 故意传非法 action：报错但必须保留 pending_escalations 定时器。
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_decide_request",
                &json!({ "child_id": child1, "request_id": ap_id, "action": "bad_action" }),
            )
            .await
            .is_err()
    );
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(
                &e.event,
                Event::RequestEscalated { request_id, is_question: false } if request_id == &ap_id
            )
    })
    .await?;

    // 已升级给人后，父会话企图抢先 allow 必须被拒绝！
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_decide_request",
                &json!({ "child_id": child1, "request_id": ap_id, "action": "allow" }),
            )
            .await
            .is_err()
    );
    // 看门狗不得对 WaitingApproval 子会话误报无输出。
    if let Some(entry) = coord.state.lock().await.running_children.get_mut(&child1) {
        entry.last_output_at = Instant::now() - Duration::from_secs(300);
    }
    check_silent_children(&coord).await;
    assert!(
        coord
            .state
            .lock()
            .await
            .running_children
            .get(&child1)
            .is_some_and(|e| e.last_wake_at.is_none()),
        "WaitingApproval 子会话不应触发无输出看门狗"
    );

    sessions
        .respond_approval(&child1, &ap_id, ApprovalDecision::Allow)
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(
                e.event,
                Event::ApprovalResolved {
                    resolved_by: DecisionActor::Human,
                    ..
                }
            )
    })
    .await?;

    // 1.5 Ask 模式父会话严禁批准子会话工具审批，子会话审批必须立即上报给人处理。
    let ask_parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("Ask 父会话安全边界".into()),
            permission: Some(PermissionMode::Ask),
            roster: Some(mock_roster(2, Some(PermissionMode::Ask), 1)),
        })
        .await
        .map_err(|e| e.to_string())?;
    let ask_child_res: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &ask_parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "Ask子", "task": "[need_approval] check" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let ask_child = ask_child_res["child_id"].as_str().unwrap_or("").to_owned();
    let ask_esc = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(ask_child.as_str())
            && matches!(
                &e.event,
                Event::RequestEscalated {
                    is_question: false,
                    ..
                }
            )
    })
    .await?;
    let ask_req_id = match ask_esc.event {
        Event::RequestEscalated { request_id, .. } => request_id,
        _ => return Err("预期 Ask 父会话子审批立即升级".into()),
    };
    assert!(
        coord
            .call_tool(
                &ask_parent.id,
                "mesh_team_decide_request",
                &json!({ "child_id": ask_child, "request_id": ask_req_id, "action": "allow" }),
            )
            .await
            .is_err(),
        "Ask 模式父会话必须被禁止执行 allow"
    );
    sessions
        .respond_approval(&ask_child, &ask_req_id, ApprovalDecision::Deny)
        .await
        .map_err(|e| e.to_string())?;

    // 2. 子会话提问：父会话直接 answer 成功并标记 ParentSession。
    let r2: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "提问子", "task": "[ask_question]" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child2 = r2["child_id"].as_str().unwrap_or("").to_owned();
    let q_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child2.as_str())
            && matches!(&e.event, Event::QuestionRequested { request } if request.awaiting_parent)
    })
    .await?;
    let q_id = match q_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    coord
        .call_tool(
            &parent.id,
            "mesh_team_decide_request",
            &json!({ "child_id": child2, "request_id": q_id, "action": "answer", "answer": "方案A" }),
        )
        .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child2.as_str())
            && matches!(
                e.event,
                Event::QuestionResolved {
                    resolved_by: DecisionActor::ParentSession,
                    ..
                }
            )
    })
    .await?;

    // 3. Running 态子会话无输出超时时，看门狗应合并唤醒父会话。
    let r3: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "静默子", "task": "[slow] silent" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child3 = r3["child_id"].as_str().unwrap_or("").to_owned();
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child3.as_str())
            && matches!(e.event, Event::TurnStarted { .. })
    })
    .await?;
    if let Some(entry) = coord.state.lock().await.running_children.get_mut(&child3) {
        entry.last_output_at = Instant::now() - Duration::from_secs(300);
    }
    check_silent_children(&coord).await;
    assert!(
        coord
            .state
            .lock()
            .await
            .running_children
            .get(&child3)
            .is_some_and(|e| e.last_wake_at.is_some()),
        "Running 态超静默阈值子会话应触发看门狗唤醒"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn auto_child_skips_parent_routing_and_projectless_child_shares_parent_dir()
-> Result<(), String> {
    let (_, sessions, coord, _, _, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("无目录父会话".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(2, Some(PermissionMode::Auto), 5)),
        })
        .await
        .map_err(|e| e.to_string())?;

    // 无目录父会话传 use_worktree: true 必须明确拒绝（禁止静默降级）。
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "task": "hello", "use_worktree": true }),
            )
            .await
            .is_err()
    );

    let r1: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "task": "[ask_question]", "use_worktree": false }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child_id = r1["child_id"].as_str().unwrap_or("").to_owned();

    // Auto 子会话触发提问时 awaiting_parent 必须为 false（不经过父会话）。
    let q_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(matches!(
        q_ev.event,
        Event::QuestionRequested { request } if !request.awaiting_parent
    ));

    // 无目录父会话与子会话必须共用 `sessions/<parent_id>/workspace`。
    let parent_sandbox = base
        .join("data/sessions")
        .join(&parent.id)
        .join("workspace");
    let child_sandbox = base.join("data/sessions").join(&child_id).join("workspace");
    assert!(parent_sandbox.is_dir(), "子会话应共用父会话沙箱目录");
    assert!(!child_sandbox.exists(), "不应为子会话另建隔离沙箱目录");

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn read_child_with_archive_flag_archives_idle_child_in_one_step() -> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("读完即归档父会话".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(2, Some(PermissionMode::Auto), 5)),
        })
        .await
        .map_err(|e| e.to_string())?;

    let spawned: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": "一次性巡检", "task": "hello-once" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child_id = spawned["child_id"].as_str().unwrap_or("").to_owned();
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let read_res: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({ "child_id": child_id, "archive": true }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(read_res["archived"], true);
    let stored = sessions
        .get_session(&child_id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        stored.archived,
        "read_child(archive=true) 应同步归档空闲子会话"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn failed_child_archive_preserves_work_and_reports_manual_tool_and_cascade_errors()
-> Result<(), String> {
    let (_, sessions, coord, git, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("归档测试".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(1, None, 5)),
        })
        .await
        .map_err(|e| e.to_string())?;
    let spawned: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({"row_id":"worker", "title":"有改动", "task":"hello", "use_worktree":true}),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let id = spawned["child_id"].as_str().ok_or("缺少子会话 ID")?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(id)
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let work = sessions.child_worktree_dir(id).join("work.txt");
    tokio::fs::write(&work, "保留")
        .await
        .map_err(|e| e.to_string())?;
    *git.archive_failure.lock().await = Some("无法保存快照".into());
    let manual = sessions.archive_session(id, true, git.as_ref()).await;
    assert!(
        matches!(manual, Err(crate::sessions::SessionError::Workspace(msg)) if msg.contains("无法保存快照"))
    );
    assert!(
        !sessions
            .get_session(id)
            .await
            .map_err(|e| e.to_string())?
            .archived
    );

    let read: serde_json::Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({"child_id":id, "archive":true}),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(read["archived"], false);
    assert!(
        read["archive_error"]
            .as_str()
            .is_some_and(|s| s.contains("无法保存快照"))
    );
    wait_ev(&mut rx, |e| {
        matches!(&e.event, Event::ChildArchiveFailed{child_id, title, detail}
        if child_id == id && title == "有改动" && detail.contains("无法保存快照"))
    })
    .await?;

    *git.archive_failure.lock().await = Some("清理工作目录失败".into());
    sessions
        .archive_session(&parent.id, true, git.as_ref())
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        matches!(&e.event, Event::ChildArchiveFailed{child_id, detail, ..}
        if child_id == id && detail.contains("清理工作目录失败"))
    })
    .await?;
    assert_eq!(
        tokio::fs::read_to_string(&work)
            .await
            .map_err(|e| e.to_string())?,
        "保留"
    );
    assert!(
        !sessions
            .get_session(id)
            .await
            .map_err(|e| e.to_string())?
            .archived
    );
    *git.archive_failure.lock().await = None;
    for _ in 0..2 {
        let child = sessions
            .archive_session(id, true, git.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        assert!(child.archived);
    }
    assert_eq!(
        git.removed.lock().await.len(),
        4,
        "三次失败、重试一次，重复归档不能再次清理"
    );
    assert!(!work.exists());
    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(base).await;
    Ok(())
}
