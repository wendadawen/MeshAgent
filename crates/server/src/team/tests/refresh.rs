//! 派工授权最小化刷新与并发保护测试：
//! 验证普通设置变更不重建常驻驱动、真实入口切换才重载、撤权即时生效并转人，以及并发刷新不反向覆盖。

use std::collections::BTreeMap;
use std::path::PathBuf;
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
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{
    TeamCoordinator, count_parent_system_turns, create_parent, spawn_mock_child, wait_session_ev,
};
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};

struct ControlledMockDriver {
    inner: MockDriver,
    open_count: AtomicUsize,
    available: AtomicBool,
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl ControlledMockDriver {
    fn new() -> Self {
        Self {
            inner: MockDriver::new(),
            open_count: AtomicUsize::new(0),
            available: AtomicBool::new(true),
            armed: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }
}

#[async_trait]
impl SessionDriver for ControlledMockDriver {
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
        self.open_count.fetch_add(1, Ordering::SeqCst);
        self.inner.open(spec).await
    }
}

struct RefreshHarness {
    store: Arc<SqliteStore>,
    providers: Arc<ProviderRegistry>,
    sessions: Arc<SessionManager>,
    coord: Arc<TeamCoordinator>,
    driver: Arc<ControlledMockDriver>,
    work_dir: PathBuf,
    base: PathBuf,
}

impl RefreshHarness {
    async fn new() -> Result<Self, String> {
        let base = std::env::temp_dir().join(format!("mesh-team-refresh-{}", Uuid::new_v4()));
        let (data_dir, work_dir) = (base.join("data"), base.join("work"));
        tokio::fs::create_dir_all(&data_dir).await.map_err(err)?;
        tokio::fs::create_dir_all(&work_dir).await.map_err(err)?;
        let store = Arc::new(SqliteStore::open_in_memory().await.map_err(err)?);
        let driver = Arc::new(ControlledMockDriver::new());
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
        Ok(Self {
            store,
            providers,
            sessions,
            coord,
            driver,
            work_dir,
            base,
        })
    }

    async fn parent(&self, title: &str) -> Result<Session, String> {
        create_parent(
            &self.sessions,
            &self.work_dir,
            title,
            PermissionMode::Auto,
            None,
        )
        .await
    }

    async fn write_delegated(&self, models: &[&str]) -> Result<(), String> {
        let mut map = BTreeMap::new();
        if !models.is_empty() {
            map.insert(ProviderKind::Mock, models);
        }
        let encoded = serde_json::to_string(&map).map_err(err)?;
        self.store
            .set_meta("delegated_models", &encoded)
            .await
            .map_err(err)
    }

    async fn publish(&self, scope: HubScope) -> Result<(), String> {
        self.sessions
            .publish_global(Event::HubInvalidated { scope })
            .await
            .map_err(err)
    }

    async fn set_available(&self, avail: bool) {
        self.driver.available.store(avail, Ordering::SeqCst);
        let _ = self.providers.refresh_all().await;
    }

    /// 清空厂商成功探测缓存，保证下一次 `probe_one` 真实进入受控 `probe()`。
    async fn clear_probe_cache(&self) {
        self.set_available(false).await;
        self.driver.available.store(true, Ordering::SeqCst);
    }

    async fn is_alive(&self, sid: &str) -> Result<bool, String> {
        Ok(self
            .sessions
            .get_session(sid)
            .await
            .map_err(err)?
            .process_alive)
    }

    async fn set_delegated_event(&self, models: &[&str]) -> Result<(), String> {
        self.write_delegated(models).await?;
        self.publish(HubScope::Settings).await
    }

    async fn call_json(&self, pid: &str, tool: &str, args: Value) -> Result<Value, String> {
        let raw = self.coord.call_tool(pid, tool, &args).await?;
        serde_json::from_str(&raw).map_err(err)
    }

    async fn mcps(
        &self,
        rx: &mut broadcast::Receiver<EventEnvelope>,
        sid: &str,
        needle: &str,
    ) -> Result<String, String> {
        self.sessions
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
        assert!(text.contains(needle), "期望包含 {needle}，实际: {text}");
        Ok(text)
    }

    fn spawn_refresh(&self) -> JoinHandle<bool> {
        let ticket = self.coord.claim_delegation_refresh_ticket();
        let coord = Arc::clone(&self.coord);
        tokio::spawn(async move { coord.refresh_delegation_at(ticket).await })
    }

    async fn wait_probe(&self) -> Result<(), String> {
        tokio::time::timeout(Duration::from_secs(3), self.driver.entered.notified())
            .await
            .map_err(|_| "等待进入 probe 超时".to_owned())
    }

    fn opens(&self) -> usize {
        self.driver.open_count.load(Ordering::SeqCst)
    }

    async fn detached_mcps(
        &self,
        rx: &mut broadcast::Receiver<EventEnvelope>,
        sid: &str,
        needle: &str,
    ) -> Result<String, String> {
        wait_session_ev(
            rx,
            sid,
            |e| matches!(e, Event::SessionUpdated { session } if !session.process_alive),
        )
        .await?;
        self.mcps(rx, sid, needle).await
    }
}

impl Drop for RefreshHarness {
    fn drop(&mut self) {
        self.coord.shutdown();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn err(e: impl ToString) -> String {
    e.to_string()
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

async fn wait_escalated(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    cid: &str,
    qid: &str,
) -> Result<(), String> {
    wait_session_ev(rx, cid, |e| {
        matches!(e, Event::RequestEscalated { request_id, is_question: true } if request_id == qid)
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
async fn non_delegation_settings_and_provider_sync_do_not_rebuild_live_drivers()
-> Result<(), String> {
    let h = RefreshHarness::new().await?;
    let mut rx = h.sessions.subscribe();
    let parent = h.parent("普通设置主会话").await?;

    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);

    // 1. 空闲热进程：名称/模型偏好/启用模型/厂商同步事件不得卸载重建或唤醒。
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
        h.publish(scope).await?;
    }
    assert!(!h.coord.refresh_delegation().await);
    assert!(
        h.is_alive(&parent.id).await?,
        "普通设置变更不得卸载空闲热进程"
    );
    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);

    // 2. 繁忙会话遇到普通设置事件也不得标脏，打断后下一轮复用原驱动且无系统唤醒。
    h.sessions
        .send_message(&parent.id, "[slow] busy", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::TextDelta { .. })
    })
    .await?;
    h.publish(HubScope::Settings).await?;
    h.publish(HubScope::Providers).await?;
    assert!(!h.coord.refresh_delegation().await);
    h.sessions
        .interrupt_session(&parent.id)
        .await
        .map_err(err)?;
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
    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);
    assert_eq!(
        count_parent_system_turns(&h.sessions, &mut rx, &parent.id, "no-wake").await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn partial_delegation_model_change_keeps_driver_alive_and_enforces_latest_models()
-> Result<(), String> {
    let h = RefreshHarness::new().await?;
    let mut rx = h.sessions.subscribe();
    h.write_delegated(&["mock-fast"]).await?;
    assert!(h.coord.refresh_delegation().await);

    let parent = h.parent("模型切换主会话").await?;
    h.mcps(&mut rx, &parent.id, "mcps=mesh_team").await?;
    let (fast_child, fast_turn) = spawn_mock_child(&h.coord, &parent.id, "快子", "r1").await?;
    wait_session_ev(
        &mut rx,
        &fast_child,
        |e| matches!(e, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &fast_turn),
    )
    .await?;
    let read_args = json!({ "child_id": fast_child, "turn_id": fast_turn });
    let _ = h
        .call_json(&parent.id, "mesh_team_read_child", read_args)
        .await?;
    let opens_before = h.opens();

    // 仅调整授权模型清单（入口仍为 mesh_team）：不重建驱动，工具立即按新清单校验。
    h.set_delegated_event(&["mock-pro"]).await?;
    assert!(h.coord.refresh_delegation().await);
    assert!(h.is_alive(&parent.id).await?);
    h.mcps(&mut rx, &parent.id, "mcps=mesh_team").await?;
    assert_eq!(h.opens(), opens_before);

    let list_val = h
        .call_json(&parent.id, "mesh_team_list_models", json!({}))
        .await?;
    let models = list_val["models"].as_array().ok_or("缺少 models")?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "mock-pro");
    let bad_spawn = json!({ "provider": "mock", "model": "mock-fast", "task": "denied" });
    assert!(
        h.call_json(&parent.id, "mesh_team_spawn_child", bad_spawn)
            .await
            .is_err()
    );
    let bad_send = json!({ "child_id": fast_child, "message": "denied-r2" });
    assert!(
        h.call_json(&parent.id, "mesh_team_send_to_child", bad_send)
            .await
            .is_err()
    );
    let ok_spawn = json!({ "provider": "mock", "model": "mock-pro", "task": "ok" });
    let pro_val = h
        .call_json(&parent.id, "mesh_team_spawn_child", ok_spawn)
        .await?;
    let pro_child = pro_val["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_session_ev(&mut rx, pro_child, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn real_delegation_toggle_and_provider_loss_reload_mcp_and_escalate_questions()
-> Result<(), String> {
    let h = RefreshHarness::new().await?;
    let mut rx = h.sessions.subscribe();
    let parent = h.parent("入口切换主会话").await?;
    let checker = h.coord.auto_approve_tool_checker();

    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    let mut opens = h.opens();

    // 1. Settings 失效开启授权：切到 mesh_team 并重建驱动。
    h.set_delegated_event(&["mock-fast"]).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_team")
        .await?;
    assert!(checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    opens += 1;
    assert_eq!(h.opens(), opens);

    // 2. 撤权立即吊销旧令牌、拒绝工具、转人挂起提问并回退 mesh_history。
    let team_token = read_token(&h.coord, &parent)?;
    let (q_child, _) = spawn_mock_child(&h.coord, &parent.id, "撤权子", "[ask_question]").await?;
    opens += 1;
    let q_id = wait_question(&mut rx, &q_child).await?;

    h.set_delegated_event(&[]).await?;
    wait_escalated(&mut rx, &q_child, &q_id).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_history")
        .await?;
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    let tok_ok = h
        .coord
        .resolve_parent_by_token(&team_token, "mesh_team_list_models");
    assert!(tok_ok.is_none());
    assert!(
        h.call_json(&parent.id, "mesh_team_list_models", json!({}))
            .await
            .is_err()
    );
    opens += 1;
    assert_eq!(h.opens(), opens);

    // 3. Providers 下线导致可用授权归零：重载并转人；持续下线不重复重载；恢复可用切回 mesh_team。
    h.set_delegated_event(&["mock-fast"]).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_team")
        .await?;
    opens += 1;

    let (p_child, _) = spawn_mock_child(&h.coord, &parent.id, "下线子", "[ask_question]").await?;
    opens += 1;
    let p_id = wait_question(&mut rx, &p_child).await?;

    h.set_available(false).await;
    h.publish(HubScope::Providers).await?;
    wait_escalated(&mut rx, &p_child, &p_id).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_history")
        .await?;
    opens += 1;
    assert_eq!(h.opens(), opens);

    h.publish(HubScope::Providers).await?;
    assert!(!h.coord.refresh_delegation().await);
    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), opens);

    h.set_available(true).await;
    h.publish(HubScope::Providers).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_team")
        .await?;
    assert_eq!(h.opens(), opens + 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_refresh_and_stale_tool_sync_cannot_overwrite_latest_authorization()
-> Result<(), String> {
    let h = RefreshHarness::new().await?;
    let mut rx = h.sessions.subscribe();
    let parent = h.parent("并发刷新主会话").await?;
    let checker = h.coord.auto_approve_tool_checker();

    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);

    // 1. 旧授权刷新挂起在 probe 期间发生撤权：旧结果必须丢弃，不得反向覆盖撤权或误重建。
    h.clear_probe_cache().await;
    h.driver.armed.store(true, Ordering::SeqCst);
    h.write_delegated(&["mock-fast"]).await?;
    let old_grant = h.spawn_refresh();
    h.wait_probe().await?;
    h.write_delegated(&[]).await?;
    let new_revoke = h.spawn_refresh();
    h.driver.release.notify_one();
    assert!(!old_grant.await.map_err(err)? && !new_revoke.await.map_err(err)?);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_eq!(h.coord.mcp_for_session(&parent)[0].name, "mesh_history");
    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);

    // 2. 反向并发：旧不可用探测（false）挂起期间恢复可用，最终必须收敛到 true 并重载。
    h.write_delegated(&["mock-fast"]).await?;
    h.set_available(false).await;
    h.driver.armed.store(true, Ordering::SeqCst);
    let old_unavail = h.spawn_refresh();
    h.wait_probe().await?;
    h.driver.available.store(true, Ordering::SeqCst);
    let new_avail = h.spawn_refresh();
    h.driver.release.notify_one();
    assert!(old_unavail.await.map_err(err)? && new_avail.await.map_err(err)?);
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_team")
        .await?;
    assert_eq!(h.opens(), 2);

    // 3. 工具层旧 sync_delegation_flag(true) 不得复活已撤权态；sync_delegation_flag(false) 须即时吊销且保留重载。
    h.write_delegated(&[]).await?;
    assert!(!h.coord.refresh_delegation().await);
    h.coord.sync_delegation_flag(true);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    assert_eq!(h.coord.mcp_for_session(&parent)[0].name, "mesh_history");
    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 3);

    h.write_delegated(&["mock-fast"]).await?;
    assert!(h.coord.refresh_delegation().await);
    h.mcps(&mut rx, &parent.id, "mcps=mesh_team").await?;
    assert_eq!(h.opens(), 4);

    let active_token = read_token(&h.coord, &parent)?;
    h.coord.sync_delegation_flag(false);
    assert!(!checker(&parent, "mcp__mesh_team__mesh_team_spawn_child"));
    let tok_ok = h
        .coord
        .resolve_parent_by_token(&active_token, "mesh_team_list_models");
    assert!(tok_ok.is_none());
    h.write_delegated(&[]).await?;
    h.publish(HubScope::Settings).await?;
    h.detached_mcps(&mut rx, &parent.id, "mcps=mesh_history")
        .await?;
    assert_eq!(h.opens(), 5);
    Ok(())
}

#[tokio::test]
async fn external_mcp_reload_path_still_rebuilds_live_sessions() -> Result<(), String> {
    let h = RefreshHarness::new().await?;
    let mut rx = h.sessions.subscribe();
    let parent = h.parent("外部MCP主会话").await?;

    h.mcps(&mut rx, &parent.id, "mcps=mesh_history").await?;
    assert_eq!(h.opens(), 1);

    let ext = ExternalMcpServer {
        name: "custom_ext".into(),
        command: "echo".into(),
        args: vec!["ok".into()],
        env: Vec::new(),
    };
    h.store.save_external_mcp(&ext).await.map_err(err)?;
    h.sessions.mark_all_mcp_dirty().await;
    h.publish(HubScope::Mcps).await?;

    let after = h.detached_mcps(&mut rx, &parent.id, "custom_ext").await?;
    assert!(after.contains("mesh_history"), "实际: {after}");
    assert_eq!(h.opens(), 2);
    Ok(())
}
