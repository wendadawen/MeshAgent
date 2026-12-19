use super::extra::mock_params;
use super::*;
use crate::sessions::SwitchAgentParams;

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
async fn restores_model_and_native_thread_directly_across_restart() -> Result<(), String> {
    let mut h = harness().await?;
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

    let to_claude = h
        .manager
        .switch_session_agent(switch(id, ProviderKind::Claude))
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(to_claude.provider, ProviderKind::Claude);
    assert_eq!(to_claude.external_id, None);
    h.manager
        .send_message(id, "NEW-B-CHANGE", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 切回原 Agent：恢复保存的模型参数与原生线程标识，并仅注入离开期间其他 Agent 的增量摘要。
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
    assert!(
        restored
            .agent_models
            .get(&ProviderKind::Mock)
            .is_some_and(|pref| pref.model == "chosen-a")
    );
    assert!(restored.agent_models.contains_key(&ProviderKind::Claude));

    let manager = h.restart_manager().await;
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
    let last_prompt = log.last().map(String::as_str).unwrap_or_default();
    assert!(
        last_prompt.starts_with("[本会话已切回当前 Agent")
            && last_prompt.contains("[用户消息]\nNEW-B-CHANGE")
            && last_prompt.ends_with("[用户最新消息]\nNEXT-A"),
        "切回 A 应注入 B 的增量上下文，实际收到: {last_prompt}"
    );
    // FakeDriver 会原样回显输入，确认 A 自身旧轮次不是作为独立历史消息被重复拉回（仅可能出现在 B 的回显正文里）。
    assert!(
        last_prompt.find("NEW-B-CHANGE") < last_prompt.find("OLD-A-ANCHOR"),
        "切回 A 必须以 B 的增量轮次开头，而非重放 A 自身旧轮次: {last_prompt}"
    );
    drop(log);
    assert_eq!(
        h.opens.lock().await.last(),
        Some(&(ProviderKind::Mock, Some("ext-1".into())))
    );

    // 再次往返切 Claude 与 Mock 仍保留各自原生线程。
    let back_claude = manager
        .switch_session_agent(switch(id, ProviderKind::Claude))
        .await
        .map_err(|err| err.to_string())?;
    assert!(back_claude.external_id.is_some());
    let back_mock = manager
        .switch_session_agent(switch(id, ProviderKind::Mock))
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(back_mock.external_id.as_deref(), Some("ext-1"));
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn lost_native_thread_resets_cleanly_without_handoff_injection() -> Result<(), String> {
    let mut h = harness().await?;
    let mut events = h.manager.subscribe();
    let session = h
        .manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|err| err.to_string())?;
    let id = &session.id;
    h.manager
        .send_message(id, "首轮消息", Vec::new(), false)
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
    h.store
        .save_session(&missing)
        .await
        .map_err(|err| err.to_string())?;
    let manager = h.restart_manager().await;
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
    assert_eq!(log.last().map(String::as_str), Some("换回后继续"));
    drop(log);
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn switch_detaches_slow_driver_async_and_sends_direct_followup() -> Result<(), String> {
    let stop_called = Arc::new(tokio::sync::Notify::new());
    let stop_release = Arc::new(tokio::sync::Notify::new());
    let log = Arc::new(Mutex::new(Vec::new()));
    let drivers: Vec<Arc<dyn SessionDriver>> = vec![
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&log),
            stop_gate: Some((Arc::clone(&stop_called), Arc::clone(&stop_release))),
            ..FakeDriverConfig::new(ProviderKind::Mock)
        })),
        Arc::new(FakeDriver::from_config(FakeDriverConfig {
            log: Arc::clone(&log),
            ..FakeDriverConfig::new(ProviderKind::Claude)
        })),
    ];
    let hub = TestHub::with_drivers("sw-fast", drivers).await?;
    let manager = &hub.manager;
    let mut events = manager.subscribe();

    let session = manager
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|e| e.to_string())?;
    let id = &session.id;
    manager
        .send_message(id, "FIRST-TURN", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut events, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 切换 Agent 时旧驱动 stop() 被阻塞：必须秒级返回且绝不落盘 handoff-raw.md。
    let switched = tokio::time::timeout(
        Duration::from_secs(2),
        manager.switch_session_agent(switch(id, ProviderKind::Claude)),
    )
    .await
    .map_err(|_| "switch_session_agent 阻塞等待了旧驱动退出".to_owned())?
    .map_err(|e| e.to_string())?;
    assert_eq!(switched.provider, ProviderKind::Claude);
    assert!(
        !hub.data_dir
            .join("sessions")
            .join(id)
            .join("handoff-raw.md")
            .exists()
    );
    tokio::time::timeout(Duration::from_secs(2), stop_called.notified())
        .await
        .map_err(|_| "后台未异步调用旧驱动 stop()".to_owned())?;
    stop_release.notify_one();

    // 下一条消息注入轻量增量交接上下文送达新 Agent（且不修改落盘原文、不写 handoff-raw.md）。
    manager
        .send_message(id, "FOLLOWUP-PROMPT", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut events, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let prompts = log.lock().await;
    let last_prompt = prompts.last().map(String::as_str).unwrap_or_default();
    assert!(
        last_prompt.contains("FIRST-TURN") && last_prompt.ends_with("FOLLOWUP-PROMPT"),
        "新切入 Agent 应收到上一 Agent 的交接摘要，实际收到: {last_prompt}"
    );
    drop(prompts);

    manager.shutdown_all().await;
    Ok(())
}
