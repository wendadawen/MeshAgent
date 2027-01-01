mod collab_flow;
mod guardrails_and_escalation;
mod hardening;
mod question_lifecycle;
mod receipts;
mod refresh;
mod restore;
mod routing_and_replay;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope, HubScope, PermissionMode, ProviderKind, Session};
use mesh_providers::{MockDriver, SessionDriver};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, broadcast};

use super::TeamCoordinator;
use crate::sessions::SessionManager;
pub(super) use crate::sessions::test_support::events::{
    count_system_turns, count_system_turns_with_barrier as count_parent_system_turns,
    count_user_messages, wait_event, wait_question_request, wait_session_event as wait_session_ev,
    wait_turn_done, wait_turn_finished, wait_turn_ok,
};
pub(super) use crate::sessions::test_support::fake_driver::{
    ArmedGate, FakeDriver, FakeDriverConfig,
};
pub(super) use crate::sessions::test_support::{TestHub, mock_delegation_map};

pub(super) fn err(e: impl ToString) -> String {
    e.to_string()
}

/// 协作协调器测试夹具：薄包装 `TestHub`，`Drop` 时自动停止协调器并回收临时目录。
pub(super) struct TeamHarness {
    pub hub: TestHub,
    pub coord: Arc<TeamCoordinator>,
}

impl Drop for TeamHarness {
    fn drop(&mut self) {
        self.coord.shutdown();
    }
}

impl std::ops::Deref for TeamHarness {
    type Target = TestHub;
    fn deref(&self) -> &Self::Target {
        &self.hub
    }
}

impl TeamHarness {
    pub(super) async fn set_delegated(
        &self,
        map: BTreeMap<ProviderKind, Vec<String>>,
    ) -> Result<(), String> {
        self.hub.set_delegated(map).await?;
        self.manager
            .publish_global(Event::HubInvalidated {
                scope: HubScope::Settings,
            })
            .await
            .map_err(err)?;
        self.coord.refresh_delegation().await;
        Ok(())
    }

    pub(super) async fn grant_mock_fast(&self) -> Result<(), String> {
        self.set_delegated(mock_delegation_map(&["mock-fast"]))
            .await
    }

    pub(super) async fn create_parent(
        &self,
        title: &str,
        permission: PermissionMode,
    ) -> Result<Session, String> {
        self.hub
            .create_session(
                ProviderKind::Mock,
                Some("mock-fast"),
                Some(title),
                Some(permission),
            )
            .await
    }

    pub(super) async fn call_json(
        &self,
        sid: &str,
        tool: &str,
        args: &Value,
    ) -> Result<Value, String> {
        let raw = self.coord.call_tool(sid, tool, args).await?;
        serde_json::from_str(&raw).map_err(err)
    }

    pub(super) async fn spawn_mock_child(
        &self,
        parent_id: &str,
        title: &str,
        task: &str,
    ) -> Result<(String, String), String> {
        spawn_mock_child(&self.coord, parent_id, title, task).await
    }
}

pub(super) async fn make_team_harness(
    escalation_timeout: Duration,
    drivers: Vec<Arc<dyn SessionDriver>>,
) -> Result<TeamHarness, String> {
    let hub = TestHub::with_drivers("team-test", drivers).await?;
    let coord = TeamCoordinator::start_with_escalation_timeout(
        Arc::clone(&hub.manager),
        hub.data_dir.clone(),
        escalation_timeout,
    )
    .await
    .map_err(err)?;
    hub.manager
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    hub.manager
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok(TeamHarness { hub, coord })
}

pub(super) async fn make_harness(escalation_timeout: Duration) -> Result<TeamHarness, String> {
    make_team_harness(escalation_timeout, vec![Arc::new(MockDriver::new())]).await
}

/// 构造不启动后台事件循环的手动 `TeamCoordinator`（供重放与滞后恢复单测使用）。
pub(super) async fn make_manual_coordinator(
    hub: &TestHub,
    escalation_timeout: Duration,
) -> Result<Arc<TeamCoordinator>, String> {
    hub.set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;
    let coord = Arc::new(TeamCoordinator {
        sessions: Arc::clone(&hub.manager),
        data_dir: hub.data_dir.clone(),
        rpc_addr: "127.0.0.1:0".parse().map_err(err)?,
        tokens: std::sync::Mutex::new(crate::team::TeamTokens::default()),
        delegation_enabled: Arc::new(AtomicBool::new(true)),
        delegation_refresh: Mutex::new(true),
        lag_recovery_running: AtomicBool::new(false),
        lag_recovery_pending: std::sync::atomic::AtomicU64::new(u64::MAX),
        escalation_timeout,
        questions: std::sync::Mutex::new(crate::team::questions::QuestionTrack::default()),
        parent_wake_locks: crate::util::KeyedLocks::default(),
        spawn_locks: crate::util::KeyedLocks::default(),
        inflight_spawns: std::sync::Mutex::new(HashMap::new()),
        dedup: crate::team::dedup::SpawnDedup::default(),
        on_child_archived: std::sync::Mutex::new(None),
        stopping: AtomicBool::new(false),
        shutdown: Arc::new(Notify::new()),
    });
    coord.start_question_clock();
    hub.manager
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    hub.manager
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok(coord)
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
    .map_err(err)?;
    let cid = val["child_id"].as_str().ok_or("缺少 child_id")?.to_owned();
    let tid = val["turn_id"].as_str().ok_or("缺少 turn_id")?.to_owned();
    Ok((cid, tid))
}

/// 用 `[ask_question]` 门控让父会话保持忙碌执行 `body`，结束后放行门控并等待父回合完成。
pub(super) async fn with_gated_parent<T>(
    sessions: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    parent_id: &str,
    answer: &str,
    body: impl AsyncFnOnce(&mut broadcast::Receiver<EventEnvelope>) -> Result<T, String>,
) -> Result<T, String> {
    sessions
        .send_message(parent_id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(err)?;
    let gate = wait_question_request(rx, parent_id, None).await?;
    let out = body(rx).await?;
    sessions
        .respond_question(parent_id, &gate.id, answer)
        .await
        .map_err(err)?;
    wait_turn_done(rx, parent_id, false).await?;
    Ok(out)
}

#[tokio::test]
async fn delegation_is_isolated_from_enabled_models_and_legacy_roster() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(5)).await?;
    let mut rx = h.manager.subscribe();

    // 即使写入旧版 enabled_models，缺省未授权时仍必须全拒绝，且会话不再带旧编组/worktree 字段。
    h.store
        .set_meta("enabled_models", r#"{"mock":["mock-fast","mock-pro"]}"#)
        .await
        .map_err(err)?;
    let parent = h
        .create_parent("无授权主会话", PermissionMode::Auto)
        .await?;
    let parent_json = serde_json::to_value(&parent).map_err(err)?;
    for removed in [
        "roster",
        "roster_row_id",
        "worktree_branch",
        "worktree_base_branch",
    ] {
        assert!(
            parent_json.get(removed).is_none(),
            "不应再存在字段 {removed}"
        );
    }

    let checker = h.coord.auto_approve_tool_checker();
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));

    h.manager
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(err)?;
    let initial_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert!(
        matches!(initial_mcps.event, Event::TextDelta { ref text } if text.ends_with("mcps=")),
        "无全局授权时不得挂载内置协作 MCP，实际: {:?}",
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
            h.coord
                .call_tool(&parent.id, tool, &json!({}))
                .await
                .is_err(),
            "未授权或已删除工具 {tool} 必须被拒"
        );
    }

    // 仅授予 mock-fast，不授予 mock-pro。
    h.grant_mock_fast().await?;
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    h.manager
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(err)?;
    let upgraded_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert!(
        matches!(upgraded_mcps.event, Event::TextDelta { ref text } if text.contains("mcps=mesh_team")),
        "授权后应切到 mesh_team，实际: {:?}",
        upgraded_mcps.event
    );

    let models_json = h
        .call_json(&parent.id, "mesh_team_list_models", &json!({}))
        .await?;
    let models = models_json["models"].as_array().ok_or("缺少 models")?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "mock-fast");

    // 未授权的 mock-pro 与已取消旧工具必须报错。
    assert!(
        h.coord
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
            h.coord
                .call_tool(&parent.id, removed, &json!({}))
                .await
                .is_err(),
            "已取消工具 {removed} 必须彻底移除"
        );
    }

    // 派发第 1 轮成功，随后撤销全局授权：第 2 轮续派必须复核并拒绝，且卸载 mesh_team。
    let (child_id, turn1) = h.spawn_mock_child(&parent.id, "子1", "round-1").await?;
    wait_turn_ok(&mut rx, &child_id, &turn1).await?;
    let read1 = h
        .call_json(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": child_id, "turn_id": turn1 }),
        )
        .await?;
    assert_eq!(read1["handled"], true);

    h.set_delegated(BTreeMap::new()).await?;
    assert!(
        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child_id, "message": "round-2-after-revoke" }),
            )
            .await
            .is_err(),
        "撤销全局授权后续派必须被拒绝"
    );

    h.manager
        .send_message(&parent.id, "[mcps]", Vec::new(), false)
        .await
        .map_err(err)?;
    let downgraded_mcps = wait_session_ev(
        &mut rx,
        &parent.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert!(
        matches!(downgraded_mcps.event, Event::TextDelta { ref text } if text.ends_with("mcps=")),
        "撤销授权后应卸载内置协作 MCP，实际: {:?}",
        downgraded_mcps.event
    );
    Ok(())
}

#[tokio::test]
async fn spawn_cwd_single_layer_busy_reject_and_stop_without_archive() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(5)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .create_parent("边界验证父会话", PermissionMode::Auto)
        .await?;
    let custom_dir = h.root.join("custom-child-dir");
    tokio::fs::create_dir_all(&custom_dir).await.map_err(err)?;

    // 指向 Hub 内部 data_dir 的 cwd 必须被拒绝。
    assert!(
        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "illegal-cwd",
                    "cwd": h.data_dir.to_string_lossy()
                }),
            )
            .await
            .is_err()
    );

    // 合法自定义 cwd 生效，且子会话运行中禁止排队续派、禁止再开孙会话。
    let spawned = h
        .call_json(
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
        .await?;
    let child_id = spawned["child_id"]
        .as_str()
        .ok_or("缺少 child_id")?
        .to_owned();
    let expected_custom = tokio::fs::canonicalize(&custom_dir).await.map_err(err)?;
    assert_eq!(
        spawned["cwd"].as_str(),
        Some(expected_custom.to_string_lossy().as_ref())
    );
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TextDelta { .. })
    })
    .await?;

    // 单层限制：子会话不可挂载 MCP、不可免审、不可调用协作工具。
    let child_snap = h.manager.get_session(&child_id).await.map_err(err)?;
    assert!(h.coord.mcp_for_session(&child_snap).is_empty());
    let checker = h.coord.auto_approve_tool_checker();
    assert!(!checker(
        &child_snap,
        "mcp__mesh_team__mesh_team_spawn_child"
    ));
    assert!(
        h.coord
            .call_tool(&child_id, "mesh_team_list_models", &json!({}))
            .await
            .is_err()
    );

    // 忙时续派必须明确拒绝，绝不排队。
    let busy_err = h
        .coord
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

    // 停止子会话不归档，再次对已空闲子会话调用保持幂等成功，且打断回执不触发父会话自动继续。
    let stopped = h
        .call_json(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": child_id }),
        )
        .await?;
    assert_eq!(stopped["status"], "interrupt_requested");
    wait_turn_done(&mut rx, &child_id, true).await?;
    let idle_stop = h
        .call_json(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": child_id }),
        )
        .await?;
    assert_eq!(idle_stop["status"], "idle");
    assert_eq!(idle_stop["child_id"], child_id);
    let after_stop = h.manager.get_session(&child_id).await.map_err(err)?;
    assert!(!after_stop.archived, "mesh_team_stop_child 不得归档子会话");
    let sys_turns =
        count_parent_system_turns(&h.manager, &mut rx, &parent.id, "stop-barrier").await?;
    assert_eq!(sys_turns, 0, "子会话被打断后不得触发父会话续跑");
    Ok(())
}
