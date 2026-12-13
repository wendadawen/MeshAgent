use super::extra::mock_params;
use super::*;
use crate::sessions::SwitchAgentParams;
use crate::storage::Store;

fn switch(id: &str, provider: ProviderKind) -> SwitchAgentParams {
    SwitchAgentParams {
        session_id: id.to_owned(),
        provider,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    }
}

#[tokio::test]
async fn restores_model_and_native_thread_with_only_intervening_history_after_restart()
-> Result<(), String> {
    let h = harness().await?;
    let mut events = h.manager.subscribe();
    let session = h
        .manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|err| err.to_string())?;
    let id = &session.id;
    h.manager
        .set_model(
            id,
            "chosen-a",
            Some("high".into()),
            Some(true),
            Some(true),
            Some("1m".into()),
        )
        .await
        .map_err(|err| err.to_string())?;
    h.manager
        .send_message(id, "OLD-A-ANCHOR", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    h.manager
        .switch_session_agent(switch(id, ProviderKind::Claude))
        .await
        .map_err(|err| err.to_string())?;
    h.manager
        .send_message(id, "NEW-B-CHANGE", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    // 离开和回来之间没有轮次时原生线程直接恢复，待注入游标仍指向实际未读历史。
    let restored = h
        .manager
        .switch_session_agent(switch(id, ProviderKind::Mock))
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(restored.model, "chosen-a");
    assert_eq!(restored.effort.as_deref(), Some("high"));
    assert_eq!(restored.context_tier.as_deref(), Some("1m"));
    assert!(restored.fast);
    assert!(restored.thinking);
    assert_eq!(restored.external_id.as_deref(), Some("ext-1"));
    assert!(restored.handoff_after_seq.is_some_and(|seq| seq > 0));

    h.manager.shutdown_all().await;
    let manager = SessionManager::new(h.store.clone(), h.providers.clone(), h.data_dir.clone());
    let mut events = manager.subscribe();
    manager
        .send_message(id, "NEXT-A", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let log = h.log.lock().await;
    let prompt = log.last().ok_or("没有收到续聊请求")?;
    assert!(prompt.contains("NEW-B-CHANGE"));
    assert!(!prompt.contains("OLD-A-ANCHOR"));
    assert!(prompt.ends_with("NEXT-A"));
    drop(log);
    assert_eq!(
        h.opens.lock().await.last(),
        Some(&(ProviderKind::Mock, Some("ext-1".into())))
    );
    assert!(
        manager
            .get_session(id)
            .await
            .map_err(|err| err.to_string())?
            .handoff_after_seq
            .is_none()
    );

    manager
        .switch_session_agent(switch(id, ProviderKind::Claude))
        .await
        .map_err(|err| err.to_string())?;
    let untouched = manager
        .switch_session_agent(switch(id, ProviderKind::Mock))
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(untouched.external_id.as_deref(), Some("ext-1"));
    assert!(untouched.handoff_after_seq.is_none());
    // 旧版本已落盘的清空事件仍是交接边界；不因移除指令而重新带入清空前的对话。
    manager.shutdown_all().await;
    let mut legacy = untouched;
    legacy.external_id = None;
    legacy.agent_profiles = None;
    legacy.context_used = Some(0);
    h.store
        .save_session_events(&legacy, vec![Event::SessionCleared])
        .await
        .map_err(|err| err.to_string())?;
    let manager = SessionManager::new(h.store.clone(), h.providers.clone(), h.data_dir.clone());
    let cleared = manager
        .switch_session_agent(switch(id, ProviderKind::Claude))
        .await
        .map_err(|err| err.to_string())?;
    assert!(cleared.external_id.is_none());
    assert!(cleared.handoff_after_seq.is_none());
    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.data_dir).await;
    Ok(())
}

#[tokio::test]
async fn lost_native_thread_gets_full_history_before_first_request() -> Result<(), String> {
    let h = harness().await?;
    let mut events = h.manager.subscribe();
    let session = h
        .manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|err| err.to_string())?;
    let id = &session.id;
    h.manager
        .send_message(id, "恢复完整原文", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    h.manager.shutdown_all().await;

    let mut missing = h
        .store
        .get_session(id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or("会话未保存")?;
    missing.external_id = Some("missing-thread".into());
    missing.handoff_after_seq = Some(u64::try_from(i64::MAX).map_err(|err| err.to_string())?);
    h.store
        .save_session(&missing)
        .await
        .map_err(|err| err.to_string())?;
    let manager = SessionManager::new(h.store.clone(), h.providers.clone(), h.data_dir.clone());
    let mut events = manager.subscribe();
    manager
        .send_message(id, "换回后继续", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let log = h.log.lock().await;
    assert!(
        log.last()
            .is_some_and(|prompt| prompt.contains("恢复完整原文"))
    );
    drop(log);
    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.data_dir).await;
    Ok(())
}

/// 慢退出驱动：只有外部放行 `stop_release` 后 `stop()` 才返回，用于确定性验证切换 Agent 不阻塞等待旧 CLI 退出。
struct SlowStopDriver {
    kind: ProviderKind,
    stop_called: Arc<tokio::sync::Notify>,
    stop_release: Arc<tokio::sync::Notify>,
    log: Arc<Mutex<Vec<String>>>,
}

struct SlowStopSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    stop_called: Arc<tokio::sync::Notify>,
    stop_release: Arc<tokio::sync::Notify>,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl DriverSession for SlowStopSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.log.lock().await.push(input.text);
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: "slow-ext".into(),
        });
        let _ = self.tx.send(DriverEvent::TextDelta { text: "ok".into() });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn stop(&self) -> Result<(), ProviderError> {
        self.stop_called.notify_one();
        self.stop_release.notified().await;
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for SlowStopDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.kind,
            label: "Slow".into(),
            protocol: "Mock".into(),
            available: true,
            version: Some("0".into()),
            models: vec![ModelInfo {
                id: "fake-model".into(),
                label: "Fake".into(),
                efforts: vec!["medium".into()],
                default_effort: Some("medium".into()),
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            default_model: Some("fake-model".into()),
            native_steer: false,
            native_compact: false,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(ProviderKind::Mock),
        }
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((
            Box::new(SlowStopSession {
                tx,
                stop_called: Arc::clone(&self.stop_called),
                stop_release: Arc::clone(&self.stop_release),
                log: Arc::clone(&self.log),
            }),
            rx,
        ))
    }
}

#[tokio::test]
async fn switch_detaches_slow_driver_async_and_defers_bounded_handoff_under_large_history()
-> Result<(), String> {
    let root = std::env::temp_dir().join(format!("mesh-sw-fast-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|e| e.to_string())?;
    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| e.to_string())?,
    );
    let stop_called = Arc::new(tokio::sync::Notify::new());
    let stop_release = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(SlowStopDriver {
        kind: ProviderKind::Mock,
        stop_called: Arc::clone(&stop_called),
        stop_release: Arc::clone(&stop_release),
        log: Arc::clone(&log),
    }));
    reg.register(Arc::new(FakeDriver {
        kind: ProviderKind::Claude,
        opens: Arc::new(Mutex::new(Vec::new())),
        log: Arc::clone(&log),
        interrupts: Arc::new(AtomicUsize::new(0)),
        approvals: Arc::new(Mutex::new(Vec::new())),
    }));
    let manager = SessionManager::new(store.clone(), Arc::new(reg), root.clone());
    let mut events = manager.subscribe();

    let session = manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|e| e.to_string())?;
    let id = &session.id;
    manager
        .send_message(id, "ANCIENT-ANCHOR-OUT-OF-WINDOW", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut events, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 在单事务中灌入 4500 条历史事件 + 尾部近期锚点，模拟超长会话。
    let mut bulk = Vec::with_capacity(4502);
    for idx in 0..4500 {
        bulk.push(Event::TextDelta {
            text: format!("chunk-{idx}"),
        });
    }
    bulk.push(Event::UserMessage {
        text: "RECENT-TAIL-ANCHOR".into(),
        images: Vec::new(),
    });
    bulk.push(Event::TextDelta {
        text: "RECENT-TAIL-REPLY".into(),
    });
    let current = manager.get_session(id).await.map_err(|e| e.to_string())?;
    store
        .save_session_events(&current, bulk)
        .await
        .map_err(|e| e.to_string())?;

    // 切换 Agent 时旧驱动 stop() 被阻塞：若切换同步等待 stop() 会直接超时死锁。
    let switched = tokio::time::timeout(
        Duration::from_secs(2),
        manager.switch_session_agent(switch(id, ProviderKind::Claude)),
    )
    .await
    .map_err(|_| "switch_session_agent 阻塞等待了旧驱动退出".to_owned())?
    .map_err(|e| e.to_string())?;
    assert_eq!(switched.provider, ProviderKind::Claude);
    assert_eq!(switched.handoff_after_seq, Some(0));
    // 切换阶段延迟构建交接，不落盘 handoff-raw.md。
    assert!(
        !root
            .join("sessions")
            .join(id)
            .join("handoff-raw.md")
            .exists()
    );
    // 后台任务已触发旧驱动 stop()，放行后完成清理。
    tokio::time::timeout(Duration::from_secs(2), stop_called.notified())
        .await
        .map_err(|_| "后台未异步调用旧驱动 stop()".to_owned())?;
    stop_release.notify_one();

    // 下一条消息发给新 Agent 时按需触发有界尾部交接：包含近期锚点且跳过窗口外远古事件。
    manager
        .send_message(id, "FOLLOWUP-PROMPT", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut events, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let prompts = log.lock().await;
    let last = prompts.last().ok_or("缺少新 Agent 首轮请求")?;
    assert!(last.contains("RECENT-TAIL-ANCHOR"));
    assert!(last.contains("RECENT-TAIL-REPLY"));
    assert!(last.contains("更早的历史事件超出交接窗口"));
    assert!(!last.contains("ANCIENT-ANCHOR-OUT-OF-WINDOW"));
    assert!(last.ends_with("FOLLOWUP-PROMPT"));
    drop(prompts);

    manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&root).await;
    Ok(())
}
