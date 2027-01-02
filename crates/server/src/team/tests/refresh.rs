//! 派工授权最小化刷新与并发保护测试：
//! 验证普通设置变更不重建热驱动、真实入口切换才重载、撤权即时生效并转人，以及并发与工具异步查询不覆盖最新状态。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope, ExternalMcpServer, HubScope, PermissionMode, Session};
use mesh_providers::SessionDriver;
use serde_json::json;
use tokio::sync::broadcast;

use super::{
    ArmedGate, FakeDriver, FakeDriverConfig, TeamCoordinator, TestHub, count_parent_system_turns,
    err, make_harness, make_team_harness, mock_delegation_map, wait_event, wait_question_request,
    wait_session_ev, wait_turn_done, wait_turn_ok,
};
use crate::sessions::SessionManager;

async fn publish(sessions: &SessionManager, scope: HubScope) -> Result<(), String> {
    sessions
        .publish_global(Event::HubInvalidated { scope })
        .await
        .map_err(err)
}

async fn assert_mcps(
    sessions: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    needle: &str,
) -> Result<String, String> {
    sessions
        .send_message(sid, "[mcps]", Vec::new(), false)
        .await
        .map_err(err)?;
    let ev = wait_session_ev(
        rx,
        sid,
        |e| matches!(e, Event::TextDelta { text } if text.contains("mcps=")),
    )
    .await?;
    wait_turn_done(rx, sid, false).await?;
    let Event::TextDelta { text } = ev.event else {
        return Err("预期包含 mcps= 的 TextDelta".into());
    };
    if needle == "mcps=" {
        assert!(text.ends_with("mcps="), "期望无内置 MCP，实际: {text}");
    } else {
        assert!(text.contains(needle), "期望包含 {needle}，实际: {text}");
    }
    Ok(text)
}

async fn wait_detached(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
) -> Result<(), String> {
    wait_session_ev(
        rx,
        sid,
        |e| matches!(e, Event::SessionUpdated { session } if !session.process_alive),
    )
    .await?;
    Ok(())
}

async fn wait_escalated_and_detached(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    cid: &str,
    qid: &str,
    pid: &str,
) -> Result<(), String> {
    // 撤权与下线路径先卸载热驱动再上报提问，两个广播来自不同异步路径，严禁假定固定先后顺序。
    let (mut escalated, mut detached) = (false, false);
    wait_event(rx, |env| {
        if env.session_id.as_deref() == Some(cid)
            && matches!(&env.event, Event::RequestEscalated { request_id } if request_id == qid)
        {
            escalated = true;
        }
        if env.session_id.as_deref() == Some(pid)
            && matches!(&env.event, Event::SessionUpdated { session } if !session.process_alive)
        {
            detached = true;
        }
        escalated && detached
    })
    .await?;
    Ok(())
}

fn read_token(coord: &TeamCoordinator, session: &Session) -> Result<String, String> {
    let bridge = coord
        .mcp_for_session(session)
        .pop()
        .ok_or("缺少内置 MCP 桥接")?;
    let kv = bridge
        .args
        .windows(2)
        .find(|p| p[0] == "--token-file")
        .ok_or("缺少令牌参数")?;
    std::fs::read_to_string(&kv[1]).map_err(err)
}

#[tokio::test]
async fn settings_sync_partial_model_change_and_external_mcp_reload() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(5)).await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .create_parent("普通设置主会话", PermissionMode::Auto)
        .await?;

    // 1. 普通设置/模型偏好/厂商同步不卸载热进程也不盲唤醒。
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    for (k, v) in [
        ("name", "Renamed-Hub"),
        (
            "model_prefs",
            r#"{"last_provider":"mock","by_provider":{"mock":{"model":"mock-pro"}}}"#,
        ),
        ("enabled_models", r#"{"mock":["mock-fast","mock-pro"]}"#),
    ] {
        h.store.set_meta(k, v).await.map_err(err)?;
    }
    for scope in [HubScope::Settings, HubScope::Providers, HubScope::Settings] {
        publish(&h.manager, scope).await?;
    }
    assert!(!h.coord.refresh_delegation().await);
    assert!(
        h.manager
            .get_session(&parent.id)
            .await
            .map_err(err)?
            .process_alive
    );
    assert_eq!(
        count_parent_system_turns(&h.manager, &mut rx, &parent.id, "no-wake").await?,
        0
    );

    // 2. 仅换授权模型（mock-fast → mock-pro，入口仍为 mesh_team）：不卸载热进程，但工具即时按新清单校验。
    h.grant_mock_fast().await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=mesh_team").await?;
    let (fast_child, fast_turn) = h.spawn_mock_child(&parent.id, "快子", "r1").await?;
    wait_turn_ok(&mut rx, &fast_child, &fast_turn).await?;
    let _ = h
        .coord
        .call_tool(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": fast_child, "turn_id": fast_turn }),
        )
        .await?;

    h.set_delegated(mock_delegation_map(&["mock-pro"])).await?;
    assert!(
        h.manager
            .get_session(&parent.id)
            .await
            .map_err(err)?
            .process_alive
    );
    let models_val = h
        .call_json(&parent.id, "mesh_team_list_models", &json!({}))
        .await?;
    let models = models_val["models"].as_array().ok_or("缺少 models")?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "mock-pro");
    assert!(
        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "provider": "mock", "model": "mock-fast", "task": "deny" })
            )
            .await
            .is_err()
    );
    assert!(
        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": fast_child, "message": "deny" })
            )
            .await
            .is_err()
    );
    let pro_val = h
        .call_json(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({ "provider": "mock", "model": "mock-pro", "task": "ok" }),
        )
        .await?;
    let pro_child = pro_val["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_turn_done(&mut rx, pro_child, false).await?;

    // 3. 外部 MCP 原有重载路径保留。
    let ext = ExternalMcpServer {
        name: "custom_ext".into(),
        command: "echo".into(),
        args: vec!["ok".into()],
        env: Vec::new(),
    };
    h.store.save_external_mcp(&ext, None).await.map_err(err)?;
    h.manager.mark_all_mcp_dirty().await;
    publish(&h.manager, HubScope::Mcps).await?;
    wait_detached(&mut rx, &parent.id).await?;
    let after = assert_mcps(&h.manager, &mut rx, &parent.id, "custom_ext").await?;
    assert!(after.contains("mesh_team"), "实际: {after}");
    Ok(())
}

#[tokio::test]
async fn real_delegation_toggle_reloads_mcp_revokes_token_and_escalates_question()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(5)).await?;
    let mut rx = h.manager.subscribe();
    let parent = h.create_parent("撤权主会话", PermissionMode::Auto).await?;
    let checker = h.coord.auto_approve_tool_checker();

    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    h.hub
        .set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;
    publish(&h.manager, HubScope::Settings).await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=mesh_team").await?;

    let team_token = read_token(&h.coord, &parent)?;
    let (q_child, _) = h
        .spawn_mock_child(&parent.id, "撤权子", "[ask_question]")
        .await?;
    let q_id = wait_question_request(&mut rx, &q_child, Some(true))
        .await?
        .id;

    h.hub.set_delegated(mock_delegation_map(&[])).await?;
    publish(&h.manager, HubScope::Settings).await?;
    wait_escalated_and_detached(&mut rx, &q_child, &q_id, &parent.id).await?;
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(h.coord.resolve_parent_by_token(&team_token).is_none());
    assert!(
        h.coord
            .call_tool(&parent.id, "mesh_team_list_models", &json!({}))
            .await
            .is_err()
    );
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    Ok(())
}

#[tokio::test]
async fn busy_driver_reuse_provider_toggle_concurrent_refresh_and_stale_tool_sync()
-> Result<(), String> {
    let available = Arc::new(AtomicBool::new(true));
    let gate = ArmedGate::new();
    let driver = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        available: Arc::clone(&available),
        probe_gate: Some(gate.clone()),
        ..FakeDriverConfig::wrapping_mock()
    }));
    let opens = Arc::clone(&driver.cfg.opens);
    let h = make_team_harness(
        Duration::from_secs(5),
        vec![driver as Arc<dyn SessionDriver>],
    )
    .await?;

    let mut rx = h.manager.subscribe();
    let parent = h
        .create_parent("受控驱动主会话", PermissionMode::Auto)
        .await?;
    let checker = h.coord.auto_approve_tool_checker();

    // 1. 繁忙会话期间收到普通 Settings/Providers 事件不标脏，打断后下一轮复用原驱动（opens 仍为 1）。
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(opens.lock().await.len(), 1);
    h.manager
        .send_message(&parent.id, "[slow] busy", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::TextDelta { .. })
    })
    .await?;
    for scope in [HubScope::Settings, HubScope::Providers] {
        publish(&h.manager, scope).await?;
    }
    assert!(!h.coord.refresh_delegation().await);
    h.manager.interrupt_session(&parent.id).await.map_err(err)?;
    wait_turn_done(&mut rx, &parent.id, true).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(opens.lock().await.len(), 1);

    // 2. 并发刷新：旧授权在 probe 处挂起期间发生撤权，串行后旧结果绝不覆盖最新撤权。
    available.store(false, Ordering::SeqCst);
    let _ = h.providers.refresh_all().await;
    available.store(true, Ordering::SeqCst);
    gate.armed.store(true, Ordering::SeqCst);
    h.hub
        .set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;
    let c1 = Arc::clone(&h.coord);
    let t_grant = tokio::spawn(async move { c1.refresh_delegation().await });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .map_err(|_| "等待旧刷新进入 probe 超时".to_owned())?;
    h.hub.set_delegated(mock_delegation_map(&[])).await?;
    let c2 = Arc::clone(&h.coord);
    let t_revoke = tokio::spawn(async move { c2.refresh_delegation().await });
    gate.release.notify_one();
    assert!(t_grant.await.map_err(err)?);
    assert!(!t_revoke.await.map_err(err)?);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(h.coord.mcp_for_session(&parent).is_empty());
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;

    // 3. 反向并发：旧不可用探测（false）挂起期间恢复可用，串行后收敛到 true。
    h.hub
        .set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;
    available.store(false, Ordering::SeqCst);
    let _ = h.providers.refresh_all().await;
    gate.armed.store(true, Ordering::SeqCst);
    let c3 = Arc::clone(&h.coord);
    let t_unavail = tokio::spawn(async move { c3.refresh_delegation().await });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .map_err(|_| "等待不可用探测超时".to_owned())?;
    available.store(true, Ordering::SeqCst);
    let c4 = Arc::clone(&h.coord);
    let t_avail = tokio::spawn(async move { c4.refresh_delegation().await });
    gate.release.notify_one();
    assert!(!t_unavail.await.map_err(err)?);
    assert!(t_avail.await.map_err(err)?);
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=mesh_team").await?;

    // 4. 工具过期 sync_delegation_flag(false)/(true) 均不得反向写坏最新状态；真实撤权可经其触发重刷。
    let valid_token = read_token(&h.coord, &parent)?;
    let opens_before_stale = opens.lock().await.len();
    h.coord.sync_delegation_flag(false);
    assert!(h.coord.refresh_delegation().await);
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(h.coord.resolve_parent_by_token(&valid_token).is_some());
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=mesh_team").await?;
    assert_eq!(opens.lock().await.len(), opens_before_stale);

    // 5. Providers 下线转人并卸载 mesh_team；持续下线不重复重建；过期 sync(true) 不复活。
    let (p_child, _) = h
        .spawn_mock_child(&parent.id, "下线子", "[ask_question]")
        .await?;
    let p_id = wait_question_request(&mut rx, &p_child, Some(true))
        .await?
        .id;
    available.store(false, Ordering::SeqCst);
    let _ = h.providers.refresh_all().await;
    publish(&h.manager, HubScope::Providers).await?;
    wait_escalated_and_detached(&mut rx, &p_child, &p_id, &parent.id).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    let opens_down = opens.lock().await.len();
    h.coord.sync_delegation_flag(true);
    publish(&h.manager, HubScope::Providers).await?;
    assert!(!h.coord.refresh_delegation().await);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(opens.lock().await.len(), opens_down);

    // 恢复可用后通过 Providers 切回 mesh_team；随后库内直接撤权并由工具 sync(false) 收敛卸载。
    available.store(true, Ordering::SeqCst);
    let _ = h.providers.refresh_all().await;
    publish(&h.manager, HubScope::Providers).await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=mesh_team").await?;
    h.hub.set_delegated(mock_delegation_map(&[])).await?;
    h.coord.sync_delegation_flag(false);
    wait_detached(&mut rx, &parent.id).await?;
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&h.manager, &mut rx, &parent.id, "mcps=").await?;
    Ok(())
}

#[tokio::test]
async fn startup_does_not_block_on_slow_provider_probe_when_delegated_models_configured()
-> Result<(), String> {
    let gate = ArmedGate::new();
    gate.armed.store(true, Ordering::SeqCst);
    let driver = Arc::new(FakeDriver::from_config(FakeDriverConfig {
        probe_gate: Some(gate.clone()),
        ..FakeDriverConfig::wrapping_mock()
    }));
    let hub = TestHub::with_drivers("team-startup", vec![driver]).await?;
    hub.set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;

    // 启动阶段绝不可同步阻塞等待外部 CLI 探测；慢驱动挂起期间 start 必须立即返回。
    let coord = tokio::time::timeout(
        Duration::from_millis(500),
        TeamCoordinator::start_with_escalation_timeout(
            Arc::clone(&hub.manager),
            hub.data_dir.clone(),
            Duration::from_secs(5),
        ),
    )
    .await
    .map_err(|_| "TeamCoordinator::start 被慢厂商探测阻塞".to_owned())?
    .map_err(err)?;
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .map_err(|_| "启动后未在后台异步校对厂商可用性".to_owned())?;
    gate.release.notify_one();
    coord.shutdown();
    Ok(())
}
