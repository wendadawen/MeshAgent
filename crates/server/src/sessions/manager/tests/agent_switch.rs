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
