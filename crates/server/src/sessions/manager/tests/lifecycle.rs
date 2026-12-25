//! 会话生命周期专项测试：协作派工隔离、自动压缩百分比策略、热进程 MCP 标脏与历史字节预算。

use super::extra::{mock_params, run_ok, send_hold, wait_ok};
use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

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
        |e| matches!(e, Event::TurnStarted { turn_id, .. } if turn_id == &id.to_string()),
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
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished { turn_id, interrupted: true, .. } if turn_id == &id.to_string()
        )
    })
    .await?;
    Ok(())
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
