//! 会话管理器单元测试（续）：审批中断、上下文压缩、归档休眠与旧版历史边界。

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type EventRx = tokio::sync::broadcast::Receiver<EventEnvelope>;

pub(super) fn mock_params(
    cwd: Option<String>,
    title: Option<String>,
    permission: Option<PermissionMode>,
) -> CreateParams {
    CreateParams {
        provider: ProviderKind::Mock,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd,
        title,
        permission,
    }
}

#[tokio::test]
async fn approval_and_interrupt_hold_queue() -> TestResult {
    let h = harness().await?;
    let (manager, log, interrupts, approvals) = (&h.manager, &h.log, &h.interrupts, &h.approvals);
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(h.cwd(), None, None))
        .await?;
    send_hold(manager, &mut rx, &session.id, "block").await?;
    let (queued, queue_id) = manager
        .send_message(&session.id, "later", Vec::new(), false)
        .await?;
    assert!(queued);
    assert!(queue_id.is_some());
    manager.interrupt_session(&session.id).await?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let detail = manager.get_session_detail(&session.id, None).await?;
    assert_eq!(detail.queue.len(), 1);
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert!(detail.pending_approvals.is_empty());
    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(log.lock().await.clone(), vec!["block".to_owned()]);
    let removed = manager
        .cancel_queued_message(&session.id, &detail.queue[0].id)
        .await?;
    assert_eq!(removed, detail.queue[0]);

    send_hold(manager, &mut rx, &session.id, "block").await?;
    let pending = manager.get_session_detail(&session.id, None).await?;
    assert_eq!(pending.session.status, SessionStatus::WaitingApproval);
    assert_eq!(pending.pending_approvals.len(), 1);
    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow, None)
        .await?;
    wait_ok(&mut rx).await?;
    let done = manager.get_session_detail(&session.id, None).await?;
    assert_eq!(done.session.status, SessionStatus::Idle);
    assert!(done.pending_approvals.is_empty());
    assert_eq!(
        approvals.lock().await.clone(),
        vec![("ap-1".into(), ApprovalDecision::Allow)]
    );
    Ok(())
}

#[tokio::test]
async fn compact_runs_lifecycle_and_rejects_busy() -> TestResult {
    let h = harness().await?;
    let manager = &h.manager;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(h.cwd(), None, None))
        .await?;
    manager.compact_session(&session.id).await?;
    wait_ok(&mut rx).await?;
    let detail = manager.get_session_detail(&session.id, None).await?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(detail.session.context_used, Some(32));

    send_hold(manager, &mut rx, &session.id, "block").await?;
    assert!(manager.compact_session(&session.id).await.is_err());

    Ok(())
}

#[tokio::test]
async fn compact_rejects_unsupported_provider_without_fake_failed_turn() -> TestResult {
    let h = harness().await?;
    let (manager, opens) = (&h.manager, &h.opens);
    let mut params = mock_params(h.cwd(), None, None);
    params.provider = ProviderKind::Claude;
    let session = manager.create_session(params).await?;
    let mut rx = manager.subscribe();

    let err = manager.compact_session(&session.id).await.err();
    assert!(
        matches!(err, Some(crate::sessions::SessionError::InvalidInput(_))),
        "{err:?}"
    );

    let detail = manager.get_session_detail(&session.id, None).await?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert!(!detail.session.unread);
    assert!(opens.lock().await.is_empty(), "不支持压缩时不应拉起驱动");
    assert!(rx.try_recv().is_err(), "不应广播任何回合事件");

    Ok(())
}

#[tokio::test]
async fn archive_and_idle_reap_release_idle_drivers_but_keep_busy() -> TestResult {
    let h = harness().await?;
    let (manager, log) = (&h.manager, &h.log);
    let mut rx = manager.subscribe();
    let cwd = h.cwd();
    let idle_s = manager
        .create_session(mock_params(cwd.clone(), None, None))
        .await?;
    let busy_s = manager.create_session(mock_params(cwd, None, None)).await?;

    run_ok(manager, &mut rx, &idle_s.id, "hello").await?;
    send_hold(manager, &mut rx, &busy_s.id, "block").await?;

    assert_eq!(manager.reap_idle_drivers(Duration::ZERO).await, 1);
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert!(manager.driver_of(&busy_s.id).await.is_some());

    run_ok(manager, &mut rx, &idle_s.id, "again").await?;
    assert!(manager.driver_of(&idle_s.id).await.is_some());

    manager.archive_session(&idle_s.id, true).await?;
    assert!(manager.driver_of(&idle_s.id).await.is_none());
    assert_eq!(log.lock().await.as_slice(), ["hello", "block", "again"]);

    manager.shutdown_all().await;
    assert!(manager.driver_of(&busy_s.id).await.is_none());

    Ok(())
}

#[tokio::test]
async fn sleep_preserves_thread_and_history_and_rejects_busy() -> TestResult {
    let h = harness().await?;
    let manager = &h.manager;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(None, None, None))
        .await?;
    run_ok(manager, &mut rx, &session.id, "first").await?;
    let before = manager.get_session(&session.id).await?;
    assert!(before.external_id.is_some());
    let slept = manager.sleep_session(&session.id).await?;
    assert_eq!(slept.external_id, before.external_id);
    assert_eq!(slept.context_used, before.context_used);
    assert!(manager.driver_of(&session.id).await.is_none());
    let after = manager.get_session_detail(&session.id, None).await?;
    assert!(
        after
            .events
            .iter()
            .any(|env| matches!(&env.event, Event::UserMessage { text, .. } if text == "first"))
    );
    send_hold(manager, &mut rx, &session.id, "block").await?;
    assert!(manager.sleep_session(&session.id).await.is_err());
    assert!(manager.driver_of(&session.id).await.is_some());
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn get_session_detail_paginates_on_turn_boundaries() -> TestResult {
    let h = harness().await?;
    let manager = &h.manager;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            h.cwd(),
            Some("分页测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;

    for prompt in ["第一轮", "第二轮", "第三轮"] {
        run_ok(manager, &mut rx, &session.id, prompt).await?;
    }

    let full = manager.get_session_detail(&session.id, Some(200)).await?;
    assert!(!full.has_more);
    assert!(full.events.len() >= 9);

    let latest = manager.get_session_detail(&session.id, Some(5)).await?;
    assert!(latest.has_more);
    assert!(matches!(
        latest.events.first().map(|e| &e.event),
        Some(Event::UserMessage { .. } | Event::TurnStarted { .. })
    ));

    let mut collected = latest.events.clone();
    let mut cursor = latest.events.first().map(|e| e.seq);
    let mut has_more = latest.has_more;
    while has_more {
        let before = cursor.ok_or("缺少翻页游标")?;
        let (mut next, more) = manager
            .get_session_history(&session.id, before, Some(5))
            .await?;
        assert!(!next.is_empty());
        next.extend(collected);
        collected = next;
        cursor = collected.first().map(|e| e.seq);
        has_more = more;
    }
    assert_eq!(
        collected.iter().map(|e| e.seq).collect::<Vec<_>>(),
        full.events.iter().map(|e| e.seq).collect::<Vec<_>>()
    );
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn switch_agent_is_idempotent_and_sends_direct_turns() -> TestResult {
    let h = harness().await?;
    let (manager, log, opens) = (&h.manager, &h.log, &h.opens);
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            h.cwd(),
            Some("切号幂等测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;

    run_ok(manager, &mut rx, &session.id, "原始需求：第一轮对话").await?;
    let before = manager.get_session(&session.id).await?;
    assert_eq!(before.external_id.as_deref(), Some("ext-1"));

    // 同厂商切模型：复用 set_model 保留 external_id 与热驱动，不写伪跨厂商 AgentSwitched，重复调用幂等短路。
    let switch = || crate::sessions::SwitchAgentParams {
        session_id: session.id.clone(),
        provider: ProviderKind::Mock,
        model: Some("mock-fast".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    let switched = manager.switch_session_agent(switch()).await?;
    assert_eq!(switched.model, "mock-fast");
    assert_eq!(switched.external_id, before.external_id);
    assert!(switched.agent_models.is_empty());
    manager.switch_session_agent(switch()).await?;

    let detail = manager.get_session_detail(&session.id, Some(100)).await?;
    assert_eq!(detail.session.external_id, before.external_id);
    assert!(
        !detail
            .events
            .iter()
            .any(|e| matches!(e.event, Event::AgentSwitched { .. }))
    );

    // 切换后热驱动续聊与休眠唤醒恢复均保持原 external_id，直接投递用户输入且不注入伪交接摘要。
    manager
        .send_message(&session.id, "[FAIL] 首轮异常", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    run_ok(manager, &mut rx, &session.id, "重试继续").await?;
    assert_eq!(opens.lock().await.len(), 1, "同厂商切模型应复用热驱动");
    manager.sleep_session(&session.id).await?;
    run_ok(manager, &mut rx, &session.id, "后续正常对话").await?;
    assert_eq!(
        *opens.lock().await,
        vec![
            (ProviderKind::Mock, None),
            (ProviderKind::Mock, Some("ext-1".into()))
        ]
    );
    assert_eq!(
        *log.lock().await,
        [
            "原始需求：第一轮对话",
            "[FAIL] 首轮异常",
            "重试继续",
            "后续正常对话"
        ]
    );

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn pin_session_syncs_without_bumping_updated_at_and_clears_on_archive() -> TestResult {
    let h = harness().await?;
    let manager = &h.manager;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            h.cwd(),
            Some("置顶测试".into()),
            Some(PermissionMode::Auto),
        ))
        .await?;
    let initial_updated_at = session.updated_at;

    let pinned = manager.pin_session(&session.id, true).await?;
    assert!(pinned.pinned_at.is_some());
    assert_eq!(pinned.updated_at, initial_updated_at);
    wait_event(&mut rx, |e| {
        matches!(e, Event::SessionUpdated { session: s } if s.id == session.id && s.pinned_at.is_some())
    })
    .await?;

    // 幂等重复置顶保留原时间戳，不修改 updated_at
    let pinned_again = manager.pin_session(&session.id, true).await?;
    assert_eq!(pinned_again.pinned_at, pinned.pinned_at);
    assert_eq!(pinned_again.updated_at, initial_updated_at);

    // 归档自动取消置顶，且归档会话禁止置顶
    let archived = manager.archive_session(&session.id, true).await?;
    assert!(archived.archived);
    assert!(archived.pinned_at.is_none());
    assert!(manager.pin_session(&session.id, true).await.is_err());

    // 恢复归档后可再次置顶并取消置顶
    let restored = manager.archive_session(&session.id, false).await?;
    assert!(!restored.archived);
    let p = manager.pin_session(&session.id, true).await?;
    assert!(p.pinned_at.is_some());
    let u = manager.pin_session(&session.id, false).await?;
    assert!(u.pinned_at.is_none());

    // 完成一轮对话自动置 unread=true，跨端 mark_session_read 消除未读且不改 updated_at
    run_ok(manager, &mut rx, &session.id, "测一下已读同步").await?;
    let after_turn = manager.get_session_detail(&session.id, None).await?;
    assert!(after_turn.session.unread);
    let finished_at = after_turn.session.updated_at;

    let read = manager.mark_session_read(&session.id).await?;
    assert!(!read.unread);
    assert_eq!(read.updated_at, finished_at);
    wait_event(
        &mut rx,
        |e| matches!(e, Event::SessionUpdated { session: s } if s.id == session.id && !s.unread),
    )
    .await?;

    // 重排多个置顶会话：持久化新顺序、忽略无效/未置顶项、保留并发新增置顶且不改 updated_at
    let mut top = Vec::new();
    for title in ["置顶一", "置顶二", "置顶三"] {
        let s = manager
            .create_session(mock_params(
                h.cwd(),
                Some(title.into()),
                Some(PermissionMode::Auto),
            ))
            .await?;
        manager.pin_session(&s.id, true).await?;
        top.push(s);
    }
    let (s1, s2, s3) = (&top[0], &top[1], &top[2]);
    let s1_upd = s1.updated_at;
    let reordered = manager
        .reorder_pinned_sessions(&[
            s2.id.clone(),
            "not-found".into(),
            session.id.clone(),
            s1.id.clone(),
            s2.id.clone(),
        ])
        .await?;
    let ids: Vec<&str> = reordered.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec![s2.id.as_str(), s1.id.as_str(), s3.id.as_str()]);
    assert!(reordered[0].pinned_at > reordered[1].pinned_at);
    assert!(reordered[1].pinned_at > reordered[2].pinned_at);
    assert_eq!(reordered[1].updated_at, s1_upd);

    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn dispatch_is_bound_to_owner_and_never_enters_user_queue() -> TestResult {
    use crate::sessions::{CreateChildParams, SessionError};
    use std::collections::BTreeMap;
    use uuid::Uuid;
    let h = harness().await?;
    let m = &h.manager;
    m.set_delegated_models(BTreeMap::from([(
        ProviderKind::Mock,
        vec!["fake-model".into()],
    )]))
    .await;
    let parent = m.create_session(mock_params(None, None, None)).await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "任务".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Ask,
            cwd: None,
        })
        .await?;
    let id = Uuid::new_v4();
    assert!(
        m.dispatch_collab_turn("other", &child.id, id, "错误派发")
            .await
            .is_err()
    );
    let mut rx = m.subscribe();
    m.dispatch_collab_turn(&parent.id, &child.id, id, "block")
        .await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::TurnStarted {turn_id, ..} if turn_id == &id.to_string()),
    )
    .await?;
    assert!(matches!(
        m.dispatch_collab_turn(&parent.id, &child.id, Uuid::new_v4(), "不得排入用户队列")
            .await,
        Err(SessionError::Busy)
    ));
    assert!(
        m.get_session_detail(&child.id, None)
            .await?
            .queue
            .is_empty()
    );
    m.interrupt_session(&child.id).await?;
    wait_event(&mut rx, |e| matches!(e, Event::TurnFinished {turn_id, interrupted: true, ..} if turn_id == &id.to_string())).await?;
    Ok(())
}

async fn wait_ok(rx: &mut EventRx) -> TestResult {
    wait_event(rx, |e| matches!(e, Event::TurnFinished { ok: true, .. })).await?;
    Ok(())
}

async fn send_hold(m: &SessionManager, rx: &mut EventRx, sid: &str, text: &str) -> TestResult {
    events::start_blocked(m, rx, sid, text).await?;
    Ok(())
}

async fn run_ok(m: &SessionManager, rx: &mut EventRx, sid: &str, text: &str) -> TestResult {
    m.send_message(sid, text, Vec::new(), false).await?;
    wait_ok(rx).await
}

#[tokio::test]
async fn codex_auto_compact_percent_lifecycle() -> TestResult {
    use ProviderKind as P;
    use std::collections::BTreeMap;
    let launches = Arc::new(Mutex::new(Vec::new()));
    let drivers: Vec<Arc<dyn SessionDriver>> = [P::Codex, P::Claude]
        .into_iter()
        .map(|kind| {
            Arc::new(FakeDriver::from_config(FakeDriverConfig {
                auto_compacts: Some(Arc::clone(&launches)),
                ..FakeDriverConfig::new(kind)
            })) as Arc<dyn SessionDriver>
        })
        .collect();
    let hub = TestHub::with_drivers("pct", drivers).await?;
    let m = &hub.manager;
    m.set_auto_compact(BTreeMap::from([
        (P::Codex, "85%".into()),
        (P::Claude, "85%".into()),
    ]))
    .await;
    let mut rx = m.subscribe();
    let params = |provider| CreateParams {
        provider,
        model: Some("m-a".into()),
        ..mock_params(None, None, None)
    };
    let cs = m.create_session(params(P::Claude)).await?;
    run_ok(m, &mut rx, &cs.id, "hi").await?;
    let s = m.create_session(params(P::Codex)).await?;
    run_ok(m, &mut rx, &s.id, "win").await?;
    assert_eq!(m.get_session(&s.id).await?.context_limit, 258_400);
    // 首轮窗口未知走原生默认；次轮已知窗口换算为 219640；第三轮复用不重开。
    run_ok(m, &mut rx, &s.id, "next").await?;
    run_ok(m, &mut rx, &s.id, "reuse").await?;
    // 空闲切模型后清空窗口并卸载旧驱动，新轮不沿用旧阈值。
    let switched = m.set_model(&s.id, "m-b", None, None, None, None).await?;
    assert_eq!(switched.context_limit, 0);
    assert!(m.driver_of(&s.id).await.is_none());
    send_hold(m, &mut rx, &s.id, "hold").await?;
    // 运行中切回 m-a，旧轮收尾上报的 400_000 不得污染新模型窗口。
    m.set_model(&s.id, "m-a", None, None, None, None).await?;
    m.respond_approval(&s.id, "ap-hold", ApprovalDecision::Allow, None)
        .await?;
    wait_ok(&mut rx).await?;
    assert_eq!(m.get_session(&s.id).await?.context_limit, 0);
    // 保留关闭与旧绝对值。
    for (val, msg) in [("off", "off-turn"), ("900000", "abs-turn")] {
        m.set_auto_compact(BTreeMap::from([(P::Codex, val.into())]))
            .await;
        run_ok(m, &mut rx, &s.id, msg).await?;
    }
    let want = vec![
        (P::Claude, Some("85%".into())),
        (P::Codex, None),
        (P::Codex, Some("219640".into())),
        (P::Codex, None),
        (P::Codex, Some("off".into())),
        (P::Codex, Some("900000".into())),
    ];
    assert_eq!(*launches.lock().await, want);
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn mcp_dirty_marked_while_busy_detaches_driver_once_turn_finishes() -> TestResult {
    let hub = TestHub::with_mock("mcp-dirty").await?;
    let manager = &hub.manager;
    let mut rx = manager.subscribe();
    let s = manager
        .create_session(mock_params(hub.cwd(), None, None))
        .await?;
    manager
        .send_message(&s.id, "[slow] busy", vec![], false)
        .await?;
    wait_event(&mut rx, |e| matches!(e, Event::TextDelta { .. })).await?;
    manager.mark_all_mcp_dirty().await;
    assert!(manager.driver_of(&s.id).await.is_some());
    manager.interrupt_session(&s.id).await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::SessionUpdated { session } if session.id == s.id && !session.process_alive)
    })
    .await?;
    assert!(manager.driver_of(&s.id).await.is_none());
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn history_byte_budget_returns_latest_tail_and_cursor_keeps_every_event() -> TestResult {
    use crate::sessions::manager::HISTORY_PAGE_BYTES;
    let h = harness().await?;
    let session = h
        .manager
        .create_session(mock_params(None, None, None))
        .await?;
    let mut seqs = Vec::new();
    for text in ["前图", "后图"] {
        let event = Event::UserMessage {
            text: text.into(),
            images: vec![mesh_protocol::ImageAttachment {
                name: "图.png".into(),
                mime_type: "image/png".into(),
                data_base64: "a".repeat(HISTORY_PAGE_BYTES / 2),
            }],
        };
        seqs.push(h.store.append_event(Some(&session.id), event).await?.seq);
    }
    let mut page = h.manager.get_session_detail(&session.id, Some(300)).await?;
    assert!(page.has_more);
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].seq, seqs[1]);
    let (prev_events, prev_has_more) = h
        .manager
        .get_session_history(&session.id, seqs[1], Some(300))
        .await?;
    assert!(!prev_has_more && prev_events.last().map(|e| e.seq) == Some(seqs[0]));
    // 即使单个事件也超预算，仍必须保留它并让游标能推进。
    page.events.insert(0, prev_events[0].clone());
    let (tail, trimmed) = h.store.finish_history_page(page.events, 1).await?;
    assert!(trimmed && tail.len() == 1 && tail[0].seq == seqs[1]);
    assert!(!h.store.finish_history_page(tail, 1).await?.1);
    Ok(())
}
