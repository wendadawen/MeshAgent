use super::extra::mock_params;
use super::*;
use crate::sessions::SwitchAgentParams;

pub(super) fn switch(id: &str, provider: ProviderKind) -> SwitchAgentParams {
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
async fn lost_native_thread_resets_and_injects_bounded_handoff_once() -> Result<(), String> {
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
    {
        let log = h.log.lock().await;
        let prompt = log.last().map(String::as_str).unwrap_or_default();
        assert!(
            prompt.contains("首轮消息") && prompt.ends_with("[用户最新消息]\n换回后继续"),
            "单 Agent 原生线程重置后首轮必须注入有界历史交接，实际收到: {prompt}"
        );
    }
    manager
        .send_message(id, "恢复后正常继续", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut events, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let log = h.log.lock().await;
    assert_eq!(log.last().map(String::as_str), Some("恢复后正常继续"));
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

#[tokio::test]
async fn switch_syncs_target_and_existing_agent_models_without_overwriting_thread_or_seq()
-> Result<(), String> {
    let h = harness().await?;
    let m = &h.manager;
    let mut rx = m.subscribe();
    let s = m
        .create_session(mock_params(None, None, Some(PermissionMode::Auto)))
        .await
        .map_err(|e| e.to_string())?;
    m.send_message(&s.id, "TURN-A1", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 跨厂商切到 Claude 并显式指定新模型：同时写入旧厂商与目标厂商模型偏好。
    let to_claude = m
        .switch_session_agent(SwitchAgentParams {
            model: Some("claude-opus".into()),
            ..switch(&s.id, ProviderKind::Claude)
        })
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        to_claude
            .agent_models
            .get(&ProviderKind::Claude)
            .map(|p| p.model.as_str()),
        Some("claude-opus")
    );
    m.send_message(&s.id, "TURN-B1", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let mock_before = h
        .store
        .get_agent_profiles(&s.id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.provider == ProviderKind::Mock)
        .ok_or("缺少 Mock 档案")?;
    assert_eq!(mock_before.external_id.as_deref(), Some("ext-1"));
    assert!(mock_before.last_seq > 0);

    // 跨厂商切回 Mock 并显式换模型：更新 agent_models 偏好，但不覆写既有 external_id 与 last_seq。
    let back_mock = m
        .switch_session_agent(SwitchAgentParams {
            model: Some("mock-v2".into()),
            ..switch(&s.id, ProviderKind::Mock)
        })
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(back_mock.external_id.as_deref(), Some("ext-1"));
    assert_eq!(
        back_mock
            .agent_models
            .get(&ProviderKind::Mock)
            .map(|p| p.model.as_str()),
        Some("mock-v2")
    );
    let mock_mid = h
        .store
        .get_agent_profiles(&s.id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.provider == ProviderKind::Mock)
        .ok_or("缺少 Mock 档案")?;
    assert_eq!(mock_mid.external_id, mock_before.external_id);
    assert_eq!(mock_mid.last_seq, mock_before.last_seq);

    // 同厂商再次切模型（此时 agent_models 已有 Mock 条目）：同步更新偏好，不推进 last_seq，不丢 external_id。
    let same_mock = m
        .switch_session_agent(SwitchAgentParams {
            model: Some("mock-v3".into()),
            ..switch(&s.id, ProviderKind::Mock)
        })
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(same_mock.external_id.as_deref(), Some("ext-1"));
    assert_eq!(
        same_mock
            .agent_models
            .get(&ProviderKind::Mock)
            .map(|p| p.model.as_str()),
        Some("mock-v3")
    );
    let mock_after = h
        .store
        .get_agent_profiles(&s.id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.provider == ProviderKind::Mock)
        .ok_or("缺少 Mock 档案")?;
    assert_eq!(mock_after.model, "mock-v3");
    assert_eq!(mock_after.external_id, mock_before.external_id);
    assert_eq!(mock_after.last_seq, mock_before.last_seq);

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn switch_agent_preserves_deferred_question_and_consistent_pending_summary()
-> Result<(), String> {
    use mesh_protocol::{DecisionActor, QuestionItem};
    use mesh_providers::DriverEvent;

    let hook = Arc::new(
        |ctx: &crate::sessions::test_support::fake_driver::TurnContext<'_>| {
            if ctx.text.ends_with("[ASK_DEFERRED]") {
                ctx.emit(DriverEvent::QuestionRequested {
                    question_id: "q-def-sw".into(),
                    items: vec![QuestionItem {
                        id: "qi".into(),
                        prompt: "请选择迁移方案".into(),
                        options: vec![mesh_protocol::QuestionOption {
                            id: "a".into(),
                            label: "灰度迁移".into(),
                            description: None,
                        }],
                        multi_select: false,
                        required: false,
                        allow_text: true,
                    }],
                    deferred: true,
                });
                ctx.finish(true);
                return Ok(true);
            }
            Ok(false)
        },
    );
    let drivers: Vec<Arc<dyn SessionDriver>> = [ProviderKind::Mock, ProviderKind::Claude]
        .into_iter()
        .map(|kind| {
            Arc::new(FakeDriver::from_config(FakeDriverConfig {
                turn_hook: Some(Arc::clone(&hook) as _),
                ..FakeDriverConfig::new(kind)
            })) as Arc<dyn SessionDriver>
        })
        .collect();
    let hub = TestHub::with_drivers("sw-def-q", drivers).await?;
    let m = &hub.manager;
    let mut rx = m.subscribe();
    let s = m
        .create_session(mock_params(None, None, Some(PermissionMode::Auto)))
        .await
        .map_err(|e| e.to_string())?;

    // 1. 产生回合后 deferred 提问，通过跨厂商切到 Claude 后点击原提问卡片（respond_question）闭合。
    m.send_message(&s.id, "[ASK_DEFERRED]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let switched = m
        .switch_session_agent(switch(&s.id, ProviderKind::Claude))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(switched.pending_summary.as_deref(), Some("请选择迁移方案"));
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::SessionUpdated { session }
                if session.provider == ProviderKind::Claude
                    && session.pending_summary.as_deref() == Some("请选择迁移方案")
        )
    })
    .await?;
    let detail = m
        .get_session_detail(&s.id, None)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(detail.pending_questions.len(), 1);
    assert_eq!(detail.pending_questions[0].id, "q-def-sw");
    assert_eq!(
        detail.session.pending_summary.as_deref(),
        Some("请选择迁移方案")
    );

    m.respond_question(&s.id, "q-def-sw", "卡片确认方案A")
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::QuestionResolved {
                question_id,
                answer,
                resolved_by: DecisionActor::Human,
            } if question_id == "q-def-sw" && answer == "卡片确认方案A"
        )
    })
    .await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let resolved = m
        .get_session_detail(&s.id, None)
        .await
        .map_err(|e| e.to_string())?;
    assert!(resolved.events.iter().any(|e|matches!(&e.event,Event::TextDelta{text} if text.contains("请选择迁移方案")&&text.contains("灰度迁移"))));
    assert!(resolved.pending_questions.is_empty());
    assert!(resolved.session.pending_summary.is_none());

    // 2. 再次产生 deferred 提问，切回 Mock 后直接发消息同样正常闭合 QuestionResolved。
    m.send_message(&s.id, "[ASK_DEFERRED]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let back = m
        .switch_session_agent(switch(&s.id, ProviderKind::Mock))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(back.pending_summary.as_deref(), Some("请选择迁移方案"));
    m.send_message(&s.id, "直接输入方案B", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::QuestionResolved {
                question_id,
                answer,
                ..
            } if question_id == "q-def-sw" && answer == "直接输入方案B"
        )
    })
    .await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        m.get_session_detail(&s.id, None)
            .await
            .map_err(|e| e.to_string())?
            .session
            .pending_summary
            .is_none()
    );

    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn has_successful_non_compact_turn_after_scans_past_32_compacts() -> Result<(), String> {
    let h = harness().await.map_err(|e| e.to_string())?;
    let m = &h.manager;
    let s = m
        .create_session(mock_params(None, None, None))
        .await
        .map_err(|e| e.to_string())?;
    let turn_pair = |tid: String, kind: mesh_protocol::TurnKind| {
        [
            Event::TurnStarted {
                turn_id: tid.clone(),
                kind,
            },
            Event::TurnFinished {
                turn_id: tid,
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 1,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
                unseen_steers: Vec::new(),
            },
        ]
    };
    let saved_chat = h
        .store
        .save_session_events(
            &s,
            turn_pair("chat-1".into(), mesh_protocol::TurnKind::Chat).into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let chat_end_seq = saved_chat.last().map_or(0, |e| e.seq);
    let compact_events: Vec<_> = (0..35)
        .flat_map(|i| turn_pair(format!("cmp-{i}"), mesh_protocol::TurnKind::Compact))
        .collect();
    h.store
        .save_session_events(&s, compact_events)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        m.has_successful_non_compact_turn_after(&s.id, 0)
            .await
            .map_err(|e| e.to_string())?
    );
    assert!(
        !m.has_successful_non_compact_turn_after(&s.id, chat_end_seq)
            .await
            .map_err(|e| e.to_string())?
    );
    m.shutdown_all().await;
    Ok(())
}
