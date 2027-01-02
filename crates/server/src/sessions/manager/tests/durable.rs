use super::*;
use crate::sessions::test_support::TestResult;
#[tokio::test]
async fn restart_holds_edited_queue_with_images_until_explicit_resume() -> TestResult {
    let mut h = harness().await?;
    let (sid, mut rx) = (
        h.create_session(ProviderKind::Mock, None, None, None)
            .await?
            .id,
        h.manager.subscribe(),
    );
    events::start_blocked(&h.manager, &mut rx, &sid, "block").await?;
    let image = mesh_protocol::ImageAttachment {
        name: "图.png".into(),
        mime_type: "image/png".into(),
        data_base64: "YQ==".into(),
    };
    let id = h
        .manager
        .send_message(&sid, "图片", vec![image.clone()], false)
        .await?
        .1
        .ok_or("未入队")?;
    h.manager.update_queued_message(&sid, &id, "保留").await?;
    h.manager
        .send_message(&sid, "继续", Vec::new(), false)
        .await?;
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(123, &[]).await?;
    let detail = m.get_session_detail(&sid, None).await?;
    assert!(detail.queue_held);
    assert_eq!(detail.queue[0].text, "保留");
    assert!(detail.queue[0].images[0].data_base64.is_empty());
    assert_eq!(m.cancel_queued_message(&sid, &id).await?.images, [image]);
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(456, &[]).await?;
    assert_eq!(
        m.get_session_detail(&sid, None).await?.queue[0].text,
        "继续"
    );
    assert_eq!(*h.log.lock().await, ["block"]);
    let mut rx = m.subscribe();
    m.resume_queue(&sid).await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(789, &[]).await?;
    assert!(m.get_session_detail(&sid, None).await?.queue.is_empty());
    assert_eq!(*h.log.lock().await, ["block", "继续"]);
    Ok(())
}

use mesh_protocol::{ErrorCode, ErrorPayload};
use mesh_providers::DriverEvent;
async fn manual_events() -> TestResult<(
    TestHub,
    String,
    tokio::sync::mpsc::UnboundedSender<DriverEvent>,
)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let driver = FakeDriver::from_config(FakeDriverConfig {
        turn_hook: Some(Arc::new(move |ctx| {
            if let Some(ch) = ctx.clone_tx() {
                let _ = tx.send(ch);
            }
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    });
    let h = TestHub::with_drivers("drain", vec![Arc::new(driver)]).await?;
    let sid = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    h.manager.send_message(&sid, "运行", vec![], false).await?;
    let ch = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .ok_or("未启动")?;
    Ok((h, sid, ch))
}
fn terminal(code: Option<ErrorCode>) -> DriverEvent {
    DriverEvent::TurnFinished {
        ok: code.is_none(),
        interrupted: false,
        error: code.map(ErrorPayload::from),
        usage: None,
    }
}
#[tokio::test]
async fn shutdown_drains_received_tail_before_detach() -> TestResult {
    let (h, sid, ch) = manual_events().await?;
    let live = h.manager.live_for(&sid).await?;
    h.manager
        .send_message(&sid, "下一条", vec![], false)
        .await?;
    let guard = live.action.lock().await;
    ch.send(DriverEvent::TextDelta {
        text: "最后一段".into(),
    })?;
    ch.send(terminal(None))?;
    let stop = h.manager.shutdown_all();
    tokio::pin!(stop);
    let done = tokio::select! {biased; _=&mut stop=>true, _=tokio::task::yield_now()=>false};
    drop(guard);
    if !done {
        stop.await;
    }
    let history = h.store.list_session_events_before(&sid, None, 100).await?;
    assert!(
        history
            .iter()
            .any(|env| matches!(&env.event, Event::TextDelta{text} if text=="最后一段"))
    );
    assert!(
        history
            .iter()
            .any(|env| matches!(&env.event, Event::TurnFinished { ok: true, .. }))
    );
    assert_eq!(live.inner.lock().await.queue.len(), 1);
    Ok(())
}
#[tokio::test]
async fn async_failures_hold_remaining_messages() -> TestResult {
    for (code, count) in [
        (ErrorCode::AgentExited, 2),
        (ErrorCode::ProviderUnavailable, 1),
    ] {
        let (h, sid, ch) = manual_events().await?;
        let mut rx = h.manager.subscribe();
        for text in ["B", "C", "D"] {
            h.manager.send_message(&sid, text, vec![], false).await?;
        }
        for i in 0..count {
            ch.send(terminal(Some(code)))?;
            wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
            if i + 1 < count {
                wait_event(&mut rx, |ev| matches!(ev, Event::TurnStarted { .. })).await?;
            }
        }
        let live = h.manager.live_for(&sid).await?;
        let _guard = live.action.lock().await;
        let state = live.inner.lock().await;
        assert!(state.is_queue_held());
        assert_eq!(state.queue.len(), 4 - count);
    }
    Ok(())
}

fn ask() -> DriverEvent {
    DriverEvent::QuestionRequested {
        question_id: "q".into(),
        items: vec![mesh_protocol::QuestionItem {
            id: "p".into(),
            prompt: "选哪个".into(),
            options: vec![],
            multi_select: false,
            required: false,
            allow_text: true,
        }],
        deferred: true,
    }
}
#[tokio::test]
async fn ordinary_queue_never_answers_later_question() -> TestResult {
    let (h, sid, ch) = manual_events().await?;
    let mut rx = h.manager.subscribe();
    h.manager
        .send_message(&sid, "顺便改标题", vec![], false)
        .await?;
    ch.send(ask())?;
    ch.send(terminal(None))?;
    wait_event(&mut rx, |ev| matches!(ev, Event::TurnStarted { .. })).await?;
    ch.send(terminal(None))?;
    wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
    assert_eq!(h.manager.list_pending().await.1.len(), 1);
    Ok(())
}
#[tokio::test]
async fn queued_answer_restarts_and_reopens_on_cancel_or_failed_delivery() -> TestResult {
    let (mut h, sid, ch) = manual_events().await?;
    let mut rx = h.manager.subscribe();
    ch.send(ask())?;
    wait_event(&mut rx, |ev| matches!(ev, Event::QuestionRequested { .. })).await?;
    h.manager.respond_question(&sid, "q", "乙").await?;
    assert!(
        h.manager
            .get_session_detail(&sid, None)
            .await?
            .pending_questions
            .is_empty()
    );
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(222, &[]).await?;
    let d = m.get_session_detail(&sid, None).await?;
    assert!(d.pending_questions.is_empty());
    assert!(m.list_pending().await.1.is_empty());
    m.cancel_queued_message(&sid, &d.queue[0].id).await?;
    assert_eq!(m.list_pending().await.1.len(), 1);
    Ok(())
}
#[tokio::test]
async fn answer_reopens_after_async_rejection() -> TestResult {
    let (h, sid, ch) = manual_events().await?;
    let mut rx = h.manager.subscribe();
    ch.send(ask())?;
    ch.send(terminal(None))?;
    wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
    h.manager.respond_question(&sid, "q", "乙").await?;
    ch.send(DriverEvent::InputAccepted {
        turn_id: "上一轮".into(),
    })?;
    ch.send(terminal(Some(ErrorCode::ProviderUnavailable)))?;
    wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
    assert_eq!(h.manager.list_pending().await.1.len(), 1);
    h.manager.respond_question(&sid, "q", "甲").await?;
    let turn_id = h.manager.observed_turn(&sid).await?.ok_or("未启动回答")?;
    ch.send(DriverEvent::InputAccepted { turn_id })?;
    wait_event(
        &mut rx,
        |ev| matches!(ev,Event::QuestionResolved{answer,..} if answer=="甲"),
    )
    .await?;
    ch.send(terminal(Some(ErrorCode::TurnFailed)))?;
    wait_event(&mut rx, |ev| matches!(ev, Event::TurnFinished { .. })).await?;
    assert!(h.manager.list_pending().await.1.is_empty());
    Ok(())
}

#[tokio::test]
async fn uncertain_deny_note_is_never_resent() -> TestResult {
    let cfg = FakeDriverConfig {
        native_steer: true,
        uncertain_steer: true,
        ..FakeDriverConfig::new(ProviderKind::Mock)
    };
    let log = cfg.log.clone();
    let steer = cfg.steered.clone();
    let h = TestHub::with_drivers("deny", vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
    let sid = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let mut rx = h.manager.subscribe();
    events::start_blocked(&h.manager, &mut rx, &sid, "block").await?;
    h.manager
        .respond_approval(
            &sid,
            "ap-1",
            ApprovalDecision::Deny,
            Some("修改说明".into()),
        )
        .await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    let live = h.manager.live_for(&sid).await?;
    let _guard = live.action.lock().await;
    assert_eq!(*steer.lock().await, ["修改说明"]);
    assert_eq!(*log.lock().await, ["block"]);
    Ok(())
}
#[tokio::test]
async fn rejected_turn_keeps_handoff_for_next_attempt() -> crate::sessions::test_support::TestResult
{
    use mesh_providers::DriverEvent;
    let cfg = FakeDriverConfig {
        turn_hook: Some(Arc::new(|ctx| {
            if ctx.text.ends_with("首次投递") {
                ctx.emit(DriverEvent::ExternalId {
                    external_id: "native".into(),
                });
                ctx.finish(false);
                return Ok(true);
            }
            Ok(false)
        })),
        ..FakeDriverConfig::new(ProviderKind::Claude)
    };
    let log = cfg.log.clone();
    let h = TestHub::with_drivers(
        "handoff",
        vec![
            Arc::new(FakeDriver::from_config(FakeDriverConfig::new(
                ProviderKind::Mock,
            ))),
            Arc::new(FakeDriver::from_config(cfg)),
        ],
    )
    .await?;
    let id = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let mut rx = h.manager.subscribe();
    for text in ["重要约束", "首次投递", "重试"] {
        if text == "首次投递" {
            h.manager
                .switch_session_agent(super::agent_switch::switch(&id, ProviderKind::Claude))
                .await?;
        }
        h.manager.send_message(&id, text, vec![], false).await?;
        wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    }
    assert!(log.lock().await[1].contains("重要约束"));
    Ok(())
}

#[tokio::test]
async fn waiting_controls_never_cross_turn_boundary() -> TestResult {
    use crate::sessions::pump::on_turn_finished;
    let (h, sid, _ch) = manual_events().await?;
    let m = &h.manager;
    m.send_message(&sid, "下一轮", vec![], false).await?;
    let live = m.live_for(&sid).await?;
    let lock = live.action.lock().await;
    let stop = m.interrupt_session(&sid);
    let steer = m.send_message(&sid, "插话", vec![], true);
    tokio::pin!(stop, steer);
    assert!(futures_util::poll!(&mut stop).is_pending());
    assert!(futures_util::poll!(&mut steer).is_pending());
    on_turn_finished(&m.engine, &live, true, false, None, None).await?;
    let next = live.inner.lock().await.turn_id().map(str::to_owned);
    drop(lock);
    assert!(stop.await.is_err());
    assert!(steer.await.is_err());
    let state = live.inner.lock().await;
    assert_eq!(state.turn_id(), next.as_deref());
    assert!(!state.interrupting() && state.queue.is_empty());
    Ok(())
}

#[tokio::test]
async fn busy_system_wakes_are_rejected_without_blocking_switch() -> TestResult {
    let h = harness().await?;
    let id = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let m = &h.manager;
    let mut rx = m.subscribe();
    events::start_blocked(m, &mut rx, &id, "block").await?;
    for i in 0..33 {
        assert!(matches!(
            m.send_system_message(&id, format!("通知{i}")).await,
            Err(crate::sessions::SessionError::Busy)
        ));
    }
    m.interrupt_session(&id).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    m.switch_session_agent(super::agent_switch::switch(&id, ProviderKind::Claude))
        .await?;
    assert_eq!(*h.log.lock().await, ["block"]);
    Ok(())
}

#[tokio::test]
async fn internal_send_uses_link_limits() -> TestResult {
    let h = harness().await?;
    let id = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let msg = "字".repeat(180_000);
    assert!(matches!(
        h.manager.send_message(&id, &msg, vec![], false).await,
        Err(crate::sessions::SessionError::InvalidInput(_))
    ));
    Ok(())
}

#[tokio::test]
async fn switched_agent_receives_question_when_steering_answer() -> TestResult {
    let cfg = FakeDriverConfig {
        native_steer: true,
        turn_hook: Some(Arc::new(|ctx| {
            ctx.emit(DriverEvent::ToolStarted {
                call_id: "tool".into(),
                name: "test".into(),
                input_summary: String::new(),
            });
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Claude)
    };
    let log = cfg.steered.clone();
    let first = FakeDriverConfig {
        turn_hook: Some(Arc::new(|ctx| {
            ctx.emit(ask());
            ctx.finish(true);
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    };
    let h = TestHub::with_drivers(
        "steer-answer",
        vec![
            Arc::new(FakeDriver::from_config(first)),
            Arc::new(FakeDriver::from_config(cfg)),
        ],
    )
    .await?;
    let id = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let mut rx = h.manager.subscribe();
    h.manager.send_message(&id, "选择", vec![], false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    h.manager
        .switch_session_agent(super::agent_switch::switch(&id, ProviderKind::Claude))
        .await?;
    h.manager.send_message(&id, "/检查", vec![], false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::ToolStarted { .. })).await?;
    h.manager.respond_question(&id, "q", "乙").await?;
    assert!(log.lock().await[0].contains("选哪个"));
    assert!(
        h.manager
            .get_session_detail(&id, None)
            .await?
            .events
            .iter()
            .any(|ev| matches!(&ev.event,Event::UserSteered{text,..} if text=="乙"))
    );
    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn crash_releases_unconfirmed_answer_for_live_catchup() -> TestResult {
    let (h, sid, ch) = manual_events().await?;
    let mut rx = h.manager.subscribe();
    ch.send(ask())?;
    ch.send(terminal(None))?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    h.manager.respond_question(&sid, "q", "乙").await?;
    let before = h.store.latest_seq().await?;
    h.store.reset_busy_sessions(123, &[]).await?;
    let recovered = h.store.list_events_since(before, 20).await?;
    assert!(recovered.iter().any(
        |e| matches!(&e.event,Event::AnswerPending{question_id,pending:false} if question_id=="q")
    ));
    Ok(())
}

/// 空闲开新一轮、插话、排队、直接答复四条路径：首页提示随第一次状态更新消失，会话顶到最前，
/// 两个查询接口都不再要求回答。
#[tokio::test]
async fn answering_clears_home_summary_and_moves_session_up() -> TestResult {
    use mesh_protocol::QuestionRequest;
    for (running, native_steer, deferred) in [
        (false, false, true),
        (true, true, true),
        (true, false, true),
        (true, false, false),
    ] {
        let case = format!("运行中={running} 插话={native_steer} 异步={deferred}");
        let mut cfg = FakeDriverConfig::new(ProviderKind::Mock);
        cfg.native_steer = native_steer;
        cfg.turn_hook = Some(Arc::new(|ctx| {
            ctx.emit(DriverEvent::TextDelta { text: "答".into() });
            Ok(true)
        }));
        let steered = Arc::clone(&cfg.steered);
        let hub = crate::sessions::test_support::TestHub::with_drivers(
            "answer-bump",
            vec![Arc::new(FakeDriver::from_config(cfg)) as Arc<dyn SessionDriver>],
        )
        .await?;
        let m = &hub.manager;
        let sid = m
            .create_session(super::extra::mock_params(hub.cwd(), None, None))
            .await?
            .id;
        let other = m
            .create_session(super::extra::mock_params(hub.cwd(), None, None))
            .await?
            .id;
        m.pin_session(&sid, true).await?;
        m.pin_session(&other, true).await?;
        if running {
            let mut rx = m.subscribe();
            m.send_message(&sid, "开始", vec![], false).await?;
            wait_event(&mut rx, |ev| matches!(ev, Event::TextDelta { .. })).await?;
        }
        let DriverEvent::QuestionRequested { items, .. } = ask() else {
            return Err("夹具不是提问".into());
        };
        {
            let live = m.live_for(&sid).await?;
            let mut state = live.inner.lock().await;
            state.pending_questions.push(QuestionRequest {
                id: "q".into(),
                session_id: sid.clone(),
                items,
                deferred,
                awaiting_parent: false,
                created_at: 1,
            });
            crate::sessions::pump::sync_pending_summary(&mut state);
            assert!(state.session.pending_summary.is_some());
            state.session.last_user_message_at = 1;
        }
        let mut rx = m.subscribe();
        m.respond_question(&sid, "q", "乙").await?;
        let mut first = None;
        wait_event(&mut rx, |ev| {
            if let Event::SessionUpdated { session } = ev
                && session.id == sid
            {
                first.get_or_insert(session.pending_summary.clone());
                return session.last_user_message_at > 1;
            }
            false
        })
        .await?;
        assert_eq!(first, Some(None), "{case}：首页提示应立即消失");
        let sessions = m.list_sessions(false).await?;
        let pin = |id: &str| {
            sessions
                .iter()
                .find(|s| s.id == id)
                .and_then(|s| s.pinned_at)
        };
        assert!(pin(&sid) > pin(&other), "{case}：应顶到置顶区首位");
        assert!(m.list_pending().await.1.is_empty(), "{case}");
        let detail = m.get_session_detail(&sid, None).await?;
        assert!(detail.pending_questions.is_empty(), "{case}");
        assert_eq!(
            steered.lock().await.len(),
            usize::from(native_steer),
            "{case}"
        );
        assert_eq!(
            detail.queue.len(),
            usize::from(running && deferred && !native_steer),
            "{case}"
        );
        m.shutdown_all().await;
    }
    Ok(())
}

/// 驱动自己开跑的一段有完整的一轮；撞上用户消息时，它的收尾不会把用户那一轮提前结束。
#[tokio::test]
async fn self_started_segment_gets_its_own_turn() -> TestResult {
    let (h, sid, ch) = manual_events().await?;
    let mut rx = h.manager.subscribe();
    ch.send(terminal(None))?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    ch.send(DriverEvent::SelfTurnStarted)?;
    ch.send(DriverEvent::TextDelta {
        text: "已收尾".into(),
    })?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnStarted {
                kind: mesh_protocol::TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::TextDelta { text } if text == "已收尾"),
    )
    .await?;
    ch.send(terminal(None))?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;

    // 用户轮次已占位，驱动才报告自启段：先到的收尾属于自启段。
    h.manager.send_message(&sid, "你好", vec![], false).await?;
    ch.send(DriverEvent::SelfTurnStarted)?;
    ch.send(terminal(None))?;
    ch.send(DriverEvent::TextDelta {
        text: "你好呀".into(),
    })?;
    let mut early = false;
    wait_event(&mut rx, |e| {
        early |= matches!(e, Event::TurnFinished { .. });
        matches!(e, Event::TextDelta { text } if text == "你好呀")
    })
    .await?;
    assert!(!early, "用户那一轮被提前收尾");
    ch.send(terminal(None))?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn idle_sweep_keeps_process_while_its_background_tasks_run() -> TestResult {
    let cfg = FakeDriverConfig::new(ProviderKind::Mock);
    let running = Arc::clone(&cfg.background_tasks);
    let h = TestHub::with_drivers("bg", vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
    let sid = h
        .create_session(ProviderKind::Mock, None, None, None)
        .await?
        .id;
    let mut rx = h.manager.subscribe();
    h.manager.send_message(&sid, "运行", vec![], false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished { .. })).await?;
    running.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(h.manager.reap_idle_drivers(Duration::ZERO).await, 0);
    running.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(h.manager.reap_idle_drivers(Duration::ZERO).await, 1);
    Ok(())
}
