//! 派工授权最小化刷新与并发保护测试：
//! 验证普通设置变更不重建热驱动、真实入口切换才重载、撤权即时生效并转人，以及并发与工具异步查询不覆盖最新状态。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    Event, EventEnvelope, ExternalMcpServer, HubScope, PermissionMode, ProviderInfo, ProviderKind,
    Session,
};
use mesh_providers::{
    DriverEvent, DriverSession, MockDriver, ProviderError, ProviderRegistry, SessionDriver,
    SessionLaunchSpec,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc};
use uuid::Uuid;

use super::{
    TeamCoordinator, count_parent_system_turns, create_parent, make_harness, set_delegated_models,
    spawn_mock_child, wait_session_ev,
};
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};

struct ProbeMockDriver {
    inner: MockDriver,
    opens: AtomicUsize,
    available: AtomicBool,
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl ProbeMockDriver {
    fn new() -> Self {
        Self {
            inner: MockDriver::new(),
            opens: AtomicUsize::new(0),
            available: AtomicBool::new(true),
            armed: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait]
impl SessionDriver for ProbeMockDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        let avail = self.available.load(Ordering::SeqCst);
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let mut info = self.inner.probe().await;
        if !avail {
            info.available = false;
            info.models.clear();
        }
        info
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.open(spec).await
    }
}

fn err(e: impl ToString) -> String {
    e.to_string()
}

fn mock_map(models: &[&str]) -> BTreeMap<ProviderKind, Vec<String>> {
    if models.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(
            ProviderKind::Mock,
            models.iter().map(|s| (*s).into()).collect(),
        )])
    }
}

async fn publish(sessions: &SessionManager, scope: HubScope) -> Result<(), String> {
    sessions
        .publish_global(Event::HubInvalidated { scope })
        .await
        .map_err(err)
}

async fn write_delegated(store: &SqliteStore, models: &[&str]) -> Result<(), String> {
    let encoded = serde_json::to_string(&mock_map(models)).map_err(err)?;
    store
        .set_meta("delegated_models", &encoded)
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
    wait_session_ev(rx, sid, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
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

async fn wait_question(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    cid: &str,
) -> Result<String, String> {
    let ev = wait_session_ev(
        rx,
        cid,
        |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    match ev.event {
        Event::QuestionRequested { request } => Ok(request.id),
        _ => Err("预期 QuestionRequested".into()),
    }
}

async fn wait_escalated_and_detached(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    cid: &str,
    qid: &str,
    pid: &str,
) -> Result<(), String> {
    // 撤权与下线路径先卸载热驱动再上报提问，两个广播来自不同异步路径，严禁假定固定先后顺序。
    let (mut escalated, mut detached) = (false, false);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(escalated && detached) {
            let env = rx.recv().await.map_err(|_| "事件流关闭".to_owned())?;
            if env.session_id.as_deref() == Some(cid)
                && matches!(
                    &env.event,
                    Event::RequestEscalated {
                        request_id,
                        is_question: true
                    } if request_id == qid
                )
            {
                escalated = true;
            }
            if env.session_id.as_deref() == Some(pid)
                && matches!(
                    &env.event,
                    Event::SessionUpdated { session } if !session.process_alive
                )
            {
                detached = true;
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "等待总控事件超时".to_owned())?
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
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent =
        create_parent(&sessions, &work_dir, "普通设置主会话", PermissionMode::Auto).await?;

    // 1. 普通设置/模型偏好/厂商同步不卸载热进程也不盲唤醒。
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    for (k, v) in [
        ("name", "Renamed-Hub"),
        (
            "model_prefs",
            r#"{"last_provider":"mock","by_provider":{"mock":{"model":"mock-pro"}}}"#,
        ),
        ("enabled_models", r#"{"mock":["mock-fast","mock-pro"]}"#),
    ] {
        store.set_meta(k, v).await.map_err(err)?;
    }
    for scope in [HubScope::Settings, HubScope::Providers, HubScope::Settings] {
        publish(&sessions, scope).await?;
    }
    assert!(!coord.refresh_delegation().await);
    assert!(
        sessions
            .get_session(&parent.id)
            .await
            .map_err(err)?
            .process_alive
    );
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "no-wake").await?,
        0
    );

    // 2. 仅换授权模型（mock-fast → mock-pro，入口仍为 mesh_team）：不卸载热进程，但工具即时按新清单校验。
    set_delegated_models(&store, &sessions, &coord, mock_map(&["mock-fast"])).await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=mesh_team").await?;
    let (fast_child, fast_turn) = spawn_mock_child(&coord, &parent.id, "快子", "r1").await?;
    wait_session_ev(
        &mut rx,
        &fast_child,
        |e| matches!(e, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &fast_turn),
    )
    .await?;
    let _ = coord
        .call_tool(
            &parent.id,
            "mesh_team_read_child",
            &json!({ "child_id": fast_child, "turn_id": fast_turn }),
        )
        .await?;

    set_delegated_models(&store, &sessions, &coord, mock_map(&["mock-pro"])).await?;
    assert!(
        sessions
            .get_session(&parent.id)
            .await
            .map_err(err)?
            .process_alive
    );
    let models_val: Value = serde_json::from_str(
        &coord
            .call_tool(&parent.id, "mesh_team_list_models", &json!({}))
            .await?,
    )
    .map_err(err)?;
    let models = models_val["models"].as_array().ok_or("缺少 models")?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "mock-pro");
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({ "provider": "mock", "model": "mock-fast", "task": "deny" })
            )
            .await
            .is_err()
    );
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_send_to_child",
                &json!({ "child_id": fast_child, "message": "deny" })
            )
            .await
            .is_err()
    );
    let pro_raw = coord
        .call_tool(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({ "provider": "mock", "model": "mock-pro", "task": "ok" }),
        )
        .await?;
    let pro_val: Value = serde_json::from_str(&pro_raw).map_err(err)?;
    let pro_child = pro_val["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_session_ev(&mut rx, pro_child, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 3. 外部 MCP 原有重载路径保留。
    let ext = ExternalMcpServer {
        name: "custom_ext".into(),
        command: "echo".into(),
        args: vec!["ok".into()],
        env: Vec::new(),
    };
    store.save_external_mcp(&ext).await.map_err(err)?;
    sessions.mark_all_mcp_dirty().await;
    publish(&sessions, HubScope::Mcps).await?;
    wait_detached(&mut rx, &parent.id).await?;
    let after = assert_mcps(&sessions, &mut rx, &parent.id, "custom_ext").await?;
    assert!(after.contains("mesh_team"), "实际: {after}");

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn real_delegation_toggle_reloads_mcp_revokes_token_and_escalates_question()
-> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(&sessions, &work_dir, "撤权主会话", PermissionMode::Auto).await?;
    let checker = coord.auto_approve_tool_checker();

    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    write_delegated(&store, &["mock-fast"]).await?;
    publish(&sessions, HubScope::Settings).await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=mesh_team").await?;

    let team_token = read_token(&coord, &parent)?;
    let (q_child, _) = spawn_mock_child(&coord, &parent.id, "撤权子", "[ask_question]").await?;
    let q_id = wait_question(&mut rx, &q_child).await?;

    write_delegated(&store, &[]).await?;
    publish(&sessions, HubScope::Settings).await?;
    wait_escalated_and_detached(&mut rx, &q_child, &q_id, &parent.id).await?;
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(coord.resolve_parent_by_token(&team_token).is_none());
    assert!(
        coord
            .call_tool(&parent.id, "mesh_team_list_models", &json!({}))
            .await
            .is_err()
    );
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn busy_driver_reuse_provider_toggle_concurrent_refresh_and_stale_tool_sync()
-> Result<(), String> {
    let base = std::env::temp_dir().join(format!("mesh-team-refresh-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (base.join("data"), base.join("work"));
    tokio::fs::create_dir_all(&data_dir).await.map_err(err)?;
    tokio::fs::create_dir_all(&work_dir).await.map_err(err)?;
    let store = Arc::new(SqliteStore::open_in_memory().await.map_err(err)?);
    let driver = Arc::new(ProbeMockDriver::new());
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let providers = Arc::new(registry);
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::clone(&providers),
        data_dir.clone(),
    ));
    let coord = TeamCoordinator::start_with_escalation_timeout(
        Arc::clone(&sessions),
        data_dir,
        Duration::from_secs(5),
    )
    .await
    .map_err(err)?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;

    let mut rx = sessions.subscribe();
    let parent =
        create_parent(&sessions, &work_dir, "受控驱动主会话", PermissionMode::Auto).await?;
    let checker = coord.auto_approve_tool_checker();

    // 1. 繁忙会话期间收到普通 Settings/Providers 事件不标脏，打断后下一轮复用原驱动（opens 仍为 1）。
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(driver.opens.load(Ordering::SeqCst), 1);
    sessions
        .send_message(&parent.id, "[slow] busy", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::TextDelta { .. })
    })
    .await?;
    for scope in [HubScope::Settings, HubScope::Providers] {
        publish(&sessions, scope).await?;
    }
    assert!(!coord.refresh_delegation().await);
    sessions.interrupt_session(&parent.id).await.map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(
            e,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(driver.opens.load(Ordering::SeqCst), 1);

    // 2. 并发刷新：旧授权在 probe 处挂起期间发生撤权，串行后旧结果绝不覆盖最新撤权。
    driver.available.store(false, Ordering::SeqCst);
    let _ = providers.refresh_all().await;
    driver.available.store(true, Ordering::SeqCst);
    driver.armed.store(true, Ordering::SeqCst);
    write_delegated(&store, &["mock-fast"]).await?;
    let c1 = Arc::clone(&coord);
    let t_grant = tokio::spawn(async move { c1.refresh_delegation().await });
    tokio::time::timeout(Duration::from_secs(3), driver.entered.notified())
        .await
        .map_err(|_| "等待旧刷新进入 probe 超时".to_owned())?;
    write_delegated(&store, &[]).await?;
    let c2 = Arc::clone(&coord);
    let t_revoke = tokio::spawn(async move { c2.refresh_delegation().await });
    driver.release.notify_one();
    assert!(t_grant.await.map_err(err)?);
    assert!(!t_revoke.await.map_err(err)?);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(coord.mcp_for_session(&parent).is_empty());
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;

    // 3. 反向并发：旧不可用探测（false）挂起期间恢复可用，串行后收敛到 true。
    write_delegated(&store, &["mock-fast"]).await?;
    driver.available.store(false, Ordering::SeqCst);
    let _ = providers.refresh_all().await;
    driver.armed.store(true, Ordering::SeqCst);
    let c3 = Arc::clone(&coord);
    let t_unavail = tokio::spawn(async move { c3.refresh_delegation().await });
    tokio::time::timeout(Duration::from_secs(3), driver.entered.notified())
        .await
        .map_err(|_| "等待不可用探测超时".to_owned())?;
    driver.available.store(true, Ordering::SeqCst);
    let c4 = Arc::clone(&coord);
    let t_avail = tokio::spawn(async move { c4.refresh_delegation().await });
    driver.release.notify_one();
    assert!(!t_unavail.await.map_err(err)?);
    assert!(t_avail.await.map_err(err)?);
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=mesh_team").await?;

    // 4. 工具过期 sync_delegation_flag(false)/(true) 均不得反向写坏最新状态；真实撤权可经其触发重刷。
    let valid_token = read_token(&coord, &parent)?;
    let opens_before_stale = driver.opens.load(Ordering::SeqCst);
    coord.sync_delegation_flag(false);
    assert!(coord.refresh_delegation().await);
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert!(coord.resolve_parent_by_token(&valid_token).is_some());
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=mesh_team").await?;
    assert_eq!(driver.opens.load(Ordering::SeqCst), opens_before_stale);

    // 5. Providers 下线转人并卸载 mesh_team；持续下线不重复重建；过期 sync(true) 不复活。
    let (p_child, _) = spawn_mock_child(&coord, &parent.id, "下线子", "[ask_question]").await?;
    let p_id = wait_question(&mut rx, &p_child).await?;
    driver.available.store(false, Ordering::SeqCst);
    let _ = providers.refresh_all().await;
    publish(&sessions, HubScope::Providers).await?;
    wait_escalated_and_detached(&mut rx, &p_child, &p_id, &parent.id).await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    let opens_down = driver.opens.load(Ordering::SeqCst);
    coord.sync_delegation_flag(true);
    publish(&sessions, HubScope::Providers).await?;
    assert!(!coord.refresh_delegation().await);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;
    assert_eq!(driver.opens.load(Ordering::SeqCst), opens_down);

    // 恢复可用后通过 Providers 切回 mesh_team；随后库内直接撤权并由工具 sync(false) 收敛卸载。
    driver.available.store(true, Ordering::SeqCst);
    let _ = providers.refresh_all().await;
    publish(&sessions, HubScope::Providers).await?;
    wait_detached(&mut rx, &parent.id).await?;
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=mesh_team").await?;
    write_delegated(&store, &[]).await?;
    coord.sync_delegation_flag(false);
    wait_detached(&mut rx, &parent.id).await?;
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_mcps(&sessions, &mut rx, &parent.id, "mcps=").await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn startup_does_not_block_on_slow_provider_probe_when_delegated_models_configured()
-> Result<(), String> {
    let base = std::env::temp_dir().join(format!("mesh-team-startup-{}", Uuid::new_v4()));
    let data_dir = base.join("data");
    tokio::fs::create_dir_all(&data_dir).await.map_err(err)?;
    let store = Arc::new(SqliteStore::open_in_memory().await.map_err(err)?);
    write_delegated(&store, &["mock-fast"]).await?;

    let driver = Arc::new(ProbeMockDriver::new());
    driver.armed.store(true, Ordering::SeqCst);
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::clone(&driver) as Arc<dyn SessionDriver>);
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(registry),
        data_dir.clone(),
    ));

    // 启动阶段绝不可同步阻塞等待外部 CLI 探测；慢驱动挂起期间 start 必须立即返回。
    let coord = tokio::time::timeout(
        Duration::from_millis(500),
        TeamCoordinator::start_with_escalation_timeout(sessions, data_dir, Duration::from_secs(5)),
    )
    .await
    .map_err(|_| "TeamCoordinator::start 被慢厂商探测阻塞".to_owned())?
    .map_err(err)?;
    tokio::time::timeout(Duration::from_secs(2), driver.entered.notified())
        .await
        .map_err(|_| "启动后未在后台异步校对厂商可用性".to_owned())?;
    driver.release.notify_one();
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
