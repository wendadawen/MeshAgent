mod collab_flow;
mod history;
mod receipts;
mod routing;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    Event, EventEnvelope, HubScope, PermissionMode, ProviderKind, RosterRow, Session,
    SessionRoster, TurnKind,
};
use mesh_providers::{MockDriver, ProviderRegistry};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::TeamCoordinator;
use crate::sessions::{CreateSessionParams, SessionManager};
use crate::storage::{SqliteStore, Store};

pub(super) type Harness = (
    Arc<SqliteStore>,
    Arc<SessionManager>,
    Arc<TeamCoordinator>,
    PathBuf,
    PathBuf,
);

pub(super) async fn make_harness(escalation_timeout: Duration) -> Result<Harness, String> {
    let base = std::env::temp_dir().join(format!("mesh-team-test-{}", Uuid::new_v4()));
    let data_dir = base.join("data");
    let work_dir = base.join("work");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| e.to_string())?;

    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(MockDriver::new()));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers),
        data_dir.clone(),
    ));
    let coord = TeamCoordinator::start_with_escalation_timeout(
        Arc::clone(&sessions),
        data_dir,
        escalation_timeout,
    )
    .await
    .map_err(|e| e.to_string())?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok((store, sessions, coord, work_dir, base))
}

pub(super) async fn set_delegated_models(
    store: &SqliteStore,
    sessions: &SessionManager,
    coord: &TeamCoordinator,
    map: BTreeMap<ProviderKind, Vec<String>>,
) -> Result<(), String> {
    let encoded = serde_json::to_string(&map).map_err(|e| e.to_string())?;
    store
        .set_meta("delegated_models", &encoded)
        .await
        .map_err(|e| e.to_string())?;
    sessions
        .publish_global(Event::HubInvalidated {
            scope: HubScope::Settings,
        })
        .await
        .map_err(|e| e.to_string())?;
    coord.refresh_delegation().await;
    sessions.mark_all_mcp_dirty().await;
    Ok(())
}

pub(super) async fn create_parent(
    sessions: &SessionManager,
    work_dir: &Path,
    title: &str,
    permission: PermissionMode,
    roster: Option<SessionRoster>,
) -> Result<Session, String> {
    sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(work_dir.to_string_lossy().into_owned()),
            title: Some(title.into()),
            permission: Some(permission),
            roster,
        })
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn wait_ev<F>(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    mut pred: F,
) -> Result<EventEnvelope, String>
where
    F: FnMut(&EventEnvelope) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("等待总控事件超时".into());
        }
        match tokio::time::timeout(remain, rx.recv()).await {
            Ok(Ok(env)) if pred(&env) => return Ok(env),
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(err)) => return Err(format!("事件通道关闭: {err}")),
            Err(_) => return Err("等待总控事件超时".into()),
        }
    }
}

pub(super) async fn wait_session_ev<F>(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    mut pred: F,
) -> Result<EventEnvelope, String>
where
    F: FnMut(&Event) -> bool,
{
    wait_ev(rx, |e| {
        e.session_id.as_deref() == Some(sid) && pred(&e.event)
    })
    .await
}

pub(super) async fn spawn_mock_child(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    title: &str,
    task: &str,
) -> Result<(String, String), String> {
    let val: Value = serde_json::from_str(
        &coord
            .call_tool(
                parent_id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "title": title,
                    "task": task
                }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let cid = val["child_id"].as_str().ok_or("缺少 child_id")?.to_owned();
    let tid = val["turn_id"].as_str().ok_or("缺少 turn_id")?.to_owned();
    Ok((cid, tid))
}

pub(super) async fn count_parent_system_turns(
    sessions: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    parent_id: &str,
    barrier: &str,
) -> Result<usize, String> {
    sessions
        .send_message(parent_id, barrier, Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        rx,
        parent_id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains(barrier)),
    )
    .await?;
    wait_session_ev(rx, parent_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let detail = sessions
        .get_session_detail(parent_id, None, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail
        .events
        .iter()
        .filter(|env| {
            matches!(
                env.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
        })
        .count())
}

#[tokio::test]
async fn delegation_is_isolated_from_enabled_models_and_legacy_roster() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();

    // 即使写入旧版 enabled_models 与会话 roster，缺省未授权时仍必须全拒绝。
    store
        .set_meta("enabled_models", r#"{"mock":["mock-fast","mock-pro"]}"#)
        .await
        .map_err(|e| e.to_string())?;
    let legacy_roster = SessionRoster {
        rows: vec![RosterRow {
            id: "legacy".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: Some(PermissionMode::Auto),
            count: 2,
        }],
        silent_wake_minutes: 5,
    };
    let parent = create_parent(
        &sessions,
        &work_dir,
        "无授权主会话",
        PermissionMode::Auto,
        Some(legacy_roster),
    )
    .await?;

    let checker = coord.auto_approve_tool_checker();
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(checker(&parent, "mcp__mesh_history__mesh_history_read"));

    sessions
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let initial_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        matches!(initial_mcps.event, Event::TextDelta { ref text } if text.contains("mcps=mesh_history")),
        "无全局授权时必须仅挂 mesh_history，实际: {:?}",
        initial_mcps.event
    );

    for tool in [
        "mesh_team_list_models",
        "mesh_team_list_children",
        "mesh_team_spawn_child",
        "mesh_team_list_roster",
        "mesh_team_worktree_summary",
        "mesh_team_worktree_merge",
        "mesh_team_worktree_discard",
    ] {
        assert!(
            coord.call_tool(&parent.id, tool, &json!({})).await.is_err(),
            "未授权或已删除工具 {tool} 必须被拒"
        );
    }

    // 仅授予 mock-fast，不授予 mock-pro。
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    sessions
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let upgraded_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        matches!(upgraded_mcps.event, Event::TextDelta { ref text } if text.contains("mcps=mesh_team")),
        "授权后应切到 mesh_team，实际: {:?}",
        upgraded_mcps.event
    );

    let models_json: Value = serde_json::from_str(
        &coord
            .call_tool(&parent.id, "mesh_team_list_models", &json!({}))
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let models = models_json["models"].as_array().ok_or("缺少 models")?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "mock-fast");

    // 未授权的 mock-pro 与已取消旧工具必须报错。
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "provider": "mock", "model": "mock-pro", "task": "denied" }),
            )
            .await
            .is_err()
    );
    for removed in [
        "mesh_team_list_roster",
        "mesh_team_worktree_summary",
        "mesh_team_worktree_merge",
        "mesh_team_worktree_discard",
    ] {
        assert!(
            coord
                .call_tool(&parent.id, removed, &json!({}))
                .await
                .is_err(),
            "已取消工具 {removed} 必须彻底移除"
        );
    }

    // 派发第 1 轮成功，随后撤销全局授权：第 2 轮续派必须复核并拒绝，且 MCP 退回 mesh_history。
    let (child_id, turn1) = spawn_mock_child(&coord, &parent.id, "子1", "round-1").await?;
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &turn1),
    )
    .await?;
    // 先读掉第 1 轮，防止父会话空转。
    let read1: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_read_child",
                &json!({ "child_id": child_id, "turn_id": turn1 }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(read1["handled"], true);

    set_delegated_models(&store, &sessions, &coord, BTreeMap::new()).await?;
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child_id, "message": "round-2-after-revoke" }),
            )
            .await
            .is_err(),
        "撤销全局授权后续派必须被拒绝"
    );

    sessions
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let downgraded_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        matches!(downgraded_mcps.event, Event::TextDelta { ref text } if text.contains("mcps=mesh_history")),
        "撤销授权后应退回 mesh_history，实际: {:?}",
        downgraded_mcps.event
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn spawn_cwd_single_layer_busy_reject_and_stop_without_archive() -> Result<(), String> {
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
        "边界验证父会话",
        PermissionMode::Auto,
        None,
    )
    .await?;
    let custom_dir = base.join("custom-child-dir");
    tokio::fs::create_dir_all(&custom_dir)
        .await
        .map_err(|e| e.to_string())?;

    // 指向 Hub 内部 data_dir 的 cwd 必须被拒绝。
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "illegal-cwd",
                    "cwd": base.join("data").to_string_lossy()
                }),
            )
            .await
            .is_err()
    );

    // 合法自定义 cwd 生效，且子会话运行中禁止排队续派、禁止再开孙会话。
    let spawned: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "title": "慢子任务",
                    "task": "[slow] long-task",
                    "cwd": custom_dir.to_string_lossy()
                }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    let child_id = spawned["child_id"]
        .as_str()
        .ok_or("缺少 child_id")?
        .to_owned();
    assert_eq!(
        spawned["cwd"].as_str(),
        Some(custom_dir.to_string_lossy().as_ref())
    );
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TextDelta { .. })
    })
    .await?;

    // 单层限制：子会话不可挂载 MCP、不可免审、不可调用总控工具。
    let child_snap = sessions
        .get_session(&child_id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(coord.mcp_for_session(&child_snap).is_empty());
    let checker = coord.auto_approve_tool_checker();
    assert!(!checker(
        &child_snap,
        "mcp__mesh_team__mesh_team_spawn_child"
    ));
    assert!(
        coord
            .call_tool(&child_id, "mesh_team_list_models", &json!({}))
            .await
            .is_err()
    );

    // 忙时续派必须明确拒绝，绝不排队。
    let busy_err = coord
        .call_tool(
            &parent.id,
            "mesh_team_send_to_child",
            &json!({ "child_id": child_id, "message": "should-reject-busy" }),
        )
        .await
        .err()
        .ok_or("子会话忙时续派必须报错")?;
    assert!(
        busy_err.contains("忙"),
        "报错应明确提示子会话忙: {busy_err}"
    );

    // 停止子会话不归档，且打断回执不触发父会话自动继续。
    let stopped: Value = serde_json::from_str(
        &coord
            .call_tool(
                &parent.id,
                "mesh_team_stop_child",
                &json!({ "child_id": child_id }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(stopped["status"], "interrupt_requested");
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let after_stop = sessions
        .get_session(&child_id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!after_stop.archived, "mesh_team_stop_child 不得归档子会话");
    let sys_turns =
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "stop-barrier").await?;
    assert_eq!(sys_turns, 0, "子会话被打断后不得触发父会话续跑");

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
