//! 子会话编组调度、审批路由与超时升级、worktree 隔离合并及父会话归档联动的集成单测。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    DecisionActor, Event, EventEnvelope, PermissionMode, ProviderKind, RosterRow, SessionRoster,
    SessionStatus,
};
use mesh_providers::{MockDriver, ProviderRegistry};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::sessions::{CreateSessionParams, SessionManager};
use crate::storage::{SqliteStore, Store};
use crate::team::TeamCoordinator;
use crate::workspace::LocalGitOps;

async fn init_temp_git_repo() -> Result<PathBuf, String> {
    let root = std::env::temp_dir().join(format!("mesh-team-git-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|e| e.to_string())?;
    let run = |args: &[&str]| {
        let root = root.clone();
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        async move {
            let out = tokio::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(&args)
                .output()
                .await
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            Ok::<(), String>(())
        }
    };
    run(&["init"]).await?;
    tokio::fs::write(root.join("README.md"), "base\n")
        .await
        .map_err(|e| e.to_string())?;
    run(&["add", "-A"]).await?;
    run(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@local",
        "commit",
        "-m",
        "init",
    ])
    .await?;
    Ok(root)
}

async fn wait_ev<F>(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    pred: F,
) -> Result<EventEnvelope, String>
where
    F: Fn(&EventEnvelope) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Err("等待目标事件超时".into());
        }
        match tokio::time::timeout(left, rx.recv()).await {
            Ok(Ok(env)) if pred(&env) => return Ok(env),
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(err)) => return Err(format!("事件通道关闭: {err}")),
            Err(_) => return Err("等待目标事件超时".into()),
        }
    }
}

async fn make_harness(
    escalation_timeout: Duration,
) -> Result<(Arc<SessionManager>, Arc<TeamCoordinator>, PathBuf, PathBuf), String> {
    let store: Arc<dyn Store> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(MockDriver::new()));
    let providers = Arc::new(providers);
    let data_dir = std::env::temp_dir().join(format!("mesh-team-data-{}", uuid::Uuid::new_v4()));
    let repo_dir = init_temp_git_repo().await?;
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store),
        providers,
        data_dir.clone(),
    ));
    let git = Arc::new(LocalGitOps::new());
    let coord = TeamCoordinator::start_with_timing(
        Arc::clone(&sessions),
        git,
        data_dir.clone(),
        escalation_timeout,
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| e.to_string())?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    Ok((sessions, coord, data_dir, repo_dir))
}

#[tokio::test]
async fn roster_concurrency_queue_worktree_merge_and_archive_cascade() -> Result<(), String> {
    let (sessions, coord, data_dir, repo_dir) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let roster = SessionRoster {
        rows: vec![RosterRow {
            id: "worker".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            permission: Some(PermissionMode::Auto),
            count: 1,
        }],
        silent_wake_minutes: 5,
    };
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("总控父会话".into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(roster),
        })
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(coord.mcp_for_session(&parent).len(), 1);

    // 启动第 1 个慢子会话（占满 count=1 槽位）+ 隔离 worktree。
    let r1: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "row_id": "worker",
                    "title": "子任务1",
                    "task": "slow 任务1",
                    "use_worktree": true
                }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(r1["status"], "started");
    let child1_id = r1["child_id"].as_str().unwrap_or("").to_owned();
    let child1_cwd = PathBuf::from(r1["cwd"].as_str().unwrap_or(""));
    assert!(r1["worktree_branch"].as_str().is_some());
    // 子会话绝不挂载总控 MCP，彻底阻断孙会话嵌套。
    let child1_sess = sessions
        .get_session(&child1_id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(coord.mcp_for_session(&child1_sess).is_empty());

    // 派发第 2 个任务应自动进入队列。
    let r2: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "row_id": "worker",
                    "title": "子任务2",
                    "task": "普通任务2",
                    "use_worktree": false
                }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(r2["status"], "queued");

    // 在子任务 1 的 worktree 写文件并等待其完工；完工后队列里的子任务 2 自动出队执行，并唤醒父会话。
    tokio::fs::write(child1_cwd.join("child1.txt"), "done by child1\n")
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1_id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 汇总并合并 child1 worktree 回父仓库。
    let summary_raw = coord
        .call_tool(
            &parent.id,
            "mesh_team_worktree_summary",
            &json!({ "child_id": child1_id }),
        )
        .await?;
    assert!(summary_raw.contains("child1.txt"));
    let merged_raw = coord
        .call_tool(
            &parent.id,
            "mesh_team_worktree_merge",
            &json!({ "child_id": child1_id, "commit_message": "merge child1" }),
        )
        .await?;
    assert!(merged_raw.contains("merged"));
    assert_eq!(
        tokio::fs::read_to_string(repo_dir.join("child1.txt"))
            .await
            .unwrap_or_default(),
        "done by child1\n"
    );

    // 等队列出队的子任务 2 完工。
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() != Some(parent.id.as_str())
            && e.session_id.as_deref() != Some(child1_id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 归档父会话应级联归档全部子会话。
    sessions
        .archive_session(&parent.id, true)
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1_id.as_str())
            && matches!(&e.event, Event::SessionUpdated { session } if session.archived)
    })
    .await?;
    let c1_after = sessions
        .get_session(&child1_id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(c1_after.archived);
    assert_eq!(c1_after.status, SessionStatus::Idle);

    coord.shutdown();
    sessions.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&data_dir).await;
    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
    Ok(())
}

#[tokio::test]
async fn child_ask_approval_routes_to_parent_and_escalates_on_timeout() -> Result<(), String> {
    let (sessions, coord, data_dir, repo_dir) = make_harness(Duration::from_millis(250)).await?;
    let mut rx = sessions.subscribe();
    let roster = SessionRoster {
        rows: vec![RosterRow {
            id: "ask-row".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            permission: Some(PermissionMode::Ask),
            count: 2,
        }],
        silent_wake_minutes: 5,
    };
    let parent = sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some("审批父会话".into()),
            permission: Some(PermissionMode::Ask),
            roster: Some(roster),
        })
        .await
        .map_err(|e| e.to_string())?;

    // 场景 1：子会话触发审批先标记 awaiting_parent=true，超时自动上报触发 RequestEscalated。
    let r1: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "ask-row", "title": "审批子1", "task": "[tool] 执行命令" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child1 = r1["child_id"].as_str().unwrap_or("").to_owned();
    let ap1_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(&e.event, Event::ApprovalRequested { request } if request.awaiting_parent)
    })
    .await?;
    let ap1_id = match ap1_ev.event {
        Event::ApprovalRequested { request } => request.id,
        _ => return Err("预期 ApprovalRequested".into()),
    };
    // 250ms 超时后应收到 RequestEscalated，随后可由人批准（DecisionActor::Human）。
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child1.as_str())
            && matches!(&e.event, Event::RequestEscalated { request_id } if request_id == &ap1_id)
    })
    .await?;
    sessions
        .respond_approval(&child1, &ap1_id, mesh_protocol::ApprovalDecision::Allow)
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

    // 场景 2：父会话直接通过 mesh_team_decide_request 批准子会话，应记录 DecisionActor::ParentSession。
    let r2: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "ask-row", "title": "审批子2", "task": "[tool] 子2命令" }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child2 = r2["child_id"].as_str().unwrap_or("").to_owned();
    let ap2_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child2.as_str())
            && matches!(&e.event, Event::ApprovalRequested { request } if request.awaiting_parent)
    })
    .await?;
    let ap2_id = match ap2_ev.event {
        Event::ApprovalRequested { request } => request.id,
        _ => return Err("预期 ApprovalRequested".into()),
    };
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_decide_request",
            &json!({ "child_id": child2, "request_id": ap2_id, "action": "allow" }),
        )
        .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child2.as_str())
            && matches!(
                e.event,
                Event::ApprovalResolved {
                    resolved_by: DecisionActor::ParentSession,
                    ..
                }
            )
    })
    .await?;

    coord.shutdown();
    sessions.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&data_dir).await;
    let _ = tokio::fs::remove_dir_all(&repo_dir).await;
    Ok(())
}
