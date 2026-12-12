//! 有界只读、脱离后新内容隔离与 `try_collab_continue` 串行合并续跑回归。

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use mesh_protocol::{
    Event, PermissionMode, ProviderKind, RosterRow, SessionRoster, SessionStatus, TurnKind,
};
use uuid::Uuid;

use super::{
    TestResult, create_child, create_parent_and_child, set_delegated, setup, wait_event,
    wait_turn_finished,
};
use crate::sessions::SessionError;
use crate::storage::Store;

#[tokio::test]
async fn delegation_defaults_deny_ignores_legacy_roster_and_enabled_models() -> TestResult {
    let h = setup().await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "子任务").await?;

    // 默认全拒绝；即使配置 enabled_models 与旧版 roster 也绝不授予派工权限。
    h.store
        .set_meta("enabled_models", r#"{"mock":["mock-a","mock-b"]}"#)
        .await?;
    h.manager
        .set_session_roster(
            &parent_id,
            SessionRoster {
                rows: vec![RosterRow {
                    id: "r1".into(),
                    provider: ProviderKind::Mock,
                    model: "mock-a".into(),
                    effort: None,
                    fast: false,
                    thinking: false,
                    context_tier: None,
                    permission: None,
                    count: 2,
                }],
                silent_wake_minutes: 0,
            },
        )
        .await?;
    assert!(h.manager.delegated_models().await?.is_empty());
    assert!(
        !h.manager
            .is_model_delegated(ProviderKind::Mock, "mock-a")
            .await?
    );
    assert!(matches!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child_id, Uuid::new_v4(), "hello")
            .await,
        Err(SessionError::InvalidInput(_))
    ));

    // 损坏 JSON 同样降级为全拒绝。
    h.store.set_meta("delegated_models", "{bad-json").await?;
    assert!(h.manager.delegated_models().await?.is_empty());

    // 授权仅返回与可用厂商模型的交集（过滤未知模型和不可用厂商）。
    set_delegated(
        &h.store,
        BTreeMap::from([
            (
                ProviderKind::Mock,
                vec![" mock-a ".into(), "mock-a".into(), "missing".into()],
            ),
            (ProviderKind::Codex, vec!["gpt-5".into()]),
        ]),
    )
    .await?;
    let allowed = h.manager.delegated_models().await?;
    assert_eq!(allowed.len(), 1);
    let mock_ids: Vec<&str> = allowed[&ProviderKind::Mock]
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(mock_ids, vec!["mock-a"]);
    assert!(
        h.manager
            .is_model_delegated(ProviderKind::Mock, "mock-a")
            .await?
    );
    assert!(
        !h.manager
            .is_model_delegated(ProviderKind::Mock, "mock-b")
            .await?
    );
    assert!(
        !h.manager
            .is_model_delegated(ProviderKind::Codex, "gpt-5")
            .await?
    );

    set_delegated(&h.store, BTreeMap::new()).await?;
    assert!(h.manager.delegated_models().await?.is_empty());
    assert!(
        !h.manager
            .is_model_delegated(ProviderKind::Mock, "mock-a")
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn read_is_bounded_readonly_and_forbids_post_detach_leak() -> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "只读子").await?;
    let mut rx = h.manager.subscribe();

    // 1. 超长输出按字符上限截断末尾，且只读查询与事件分页绝不消费 handled_at。
    let t1 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t1, "[LONG:中文输出]")
        .await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t1.to_string())).await?;

    let bounded = h
        .manager
        .read_collab_turn(&parent_id, &child_id, Some(&t1.to_string()), Some(12))
        .await?;
    assert!(bounded.truncated);
    assert_eq!(bounded.text.chars().count(), 12);
    assert!(bounded.text.ends_with("09|"));
    assert_eq!(bounded.turn.handled_at, None);
    let evs = h
        .manager
        .list_collab_turn_events(&parent_id, &child_id, &t1.to_string(), None, 50)
        .await?;
    assert!(!evs.is_empty());
    let children = h.manager.list_collab_children(&parent_id).await?;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].turns[0].handled_at, None);

    // 2. 运行中轮次不可被显式处理消费；脱离后旧父绝不能读脱离后的任何新内容。
    let t2 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t2, "[HOLD]")
        .await?;
    let before_ev = wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("before-detach"))
    })
    .await?;
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, &[t2.to_string()])
            .await?,
        0
    );
    let cutoff = before_ev.seq;
    let detached = h
        .store
        .detach_collab_child(&parent_id, &child_id, cutoff, 9_999)
        .await?;
    assert_eq!(detached.parent_id, None);
    if let Some(live) = h.manager.lives.lock().await.get(&child_id).cloned() {
        let mut st = live.inner.lock().await;
        st.session.parent_id = None;
        st.dispatched = false;
    }
    h.manager.interrupt_session(&child_id).await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t2.to_string())).await?;
    h.manager
        .send_message(&child_id, "SECRET_AFTER_DETACH", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;

    // 3. 旧父仅可只读脱离前定格区间，绝不看到脱离后新内容，也不能再派工。
    let snap = h
        .manager
        .read_collab_turn(&parent_id, &child_id, Some(&t2.to_string()), None)
        .await?;
    assert!(snap.detached);
    assert_eq!(snap.turn.end_seq, Some(cutoff));
    assert!(snap.text.contains("before-detach-output"));
    assert!(!snap.text.contains("SECRET_AFTER_DETACH"));
    let latest_snap = h
        .manager
        .read_collab_turn(&parent_id, &child_id, None, None)
        .await?;
    assert!(!latest_snap.text.contains("SECRET_AFTER_DETACH"));
    let post_evs = h
        .manager
        .list_collab_turn_events(&parent_id, &child_id, &t2.to_string(), None, 200)
        .await?;
    assert!(post_evs.iter().all(|e| e.seq <= cutoff));
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child_id, Uuid::new_v4(), "no-longer-yours")
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn try_collab_continue_serializes_merges_four_by_two_and_obeys_all_guards() -> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, c1) = create_parent_and_child(&h, "子1").await?;
    let c2 = create_child(&h, &parent_id, "子2", "mock-a", PermissionMode::Auto).await?;
    let c3 = create_child(&h, &parent_id, "子3", "mock-a", PermissionMode::Auto).await?;
    let c4 = create_child(&h, &parent_id, "子4", "mock-a", PermissionMode::Auto).await?;
    let c_run = create_child(&h, &parent_id, "运行中子", "mock-a", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    // 1. 主会话进入阻塞忙态，并压入一条真人排队。
    h.manager
        .send_message(&parent_id, "[BLOCK]", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    let (queued, qid) = h
        .manager
        .send_message(&parent_id, "human-queued", Vec::new(), false)
        .await?;
    assert!(queued);

    // 2. 4 个子会话各完成 2 轮（共 8 轮，含成功与失败），另有 1 个仍在运行中。
    let mut all_turn_ids = Vec::new();
    for (idx, cid) in [&c1, &c2, &c3, &c4].iter().enumerate() {
        for round in 1..=2 {
            let tid = Uuid::new_v4();
            let payload = if idx == 3 && round == 2 {
                "[FAIL]".to_owned()
            } else {
                format!("c{idx}-r{round}")
            };
            h.manager
                .dispatch_collab_turn(&parent_id, cid, tid, &payload)
                .await?;
            wait_turn_finished(&mut rx, cid, Some(&tid.to_string())).await?;
            all_turn_ids.push(tid.to_string());
        }
    }
    let t_running = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &c_run, t_running, "[HOLD]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(c_run.as_str())
            && matches!(e.event, Event::TurnStarted { .. })
    })
    .await?;

    // 3. 忙态、搁置真人排队、暂停、待回答异步提问均不得触发续跑，且不消费 handled_at。
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "busy".into())
            .await?
            .is_empty()
    );
    h.manager.interrupt_session(&parent_id).await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "blocked-by-queue".into())
            .await?
            .is_empty()
    );
    h.manager
        .cancel_queued_message(&parent_id, &qid.ok_or("缺少队列 ID")?)
        .await?;
    assert!(h.store.set_auto_continue_paused(&parent_id, true).await?);
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "paused".into())
            .await?
            .is_empty()
    );
    assert!(h.store.set_auto_continue_paused(&parent_id, false).await?);

    h.manager
        .send_message(&parent_id, "[DEFERRED_Q]", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert_eq!(
        h.manager.get_session(&parent_id).await?.status,
        SessionStatus::Idle
    );
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "blocked-by-question".into())
            .await?
            .is_empty()
    );
    h.manager
        .send_message(&parent_id, "answer-q", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;

    // 4. 主动处理其中 2 轮，再验证驱动启动失败不消费剩余 6 轮、Error 态不自动续跑。
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, &all_turn_ids[0..2])
            .await?,
        2
    );
    h.fail_send.store(true, Ordering::SeqCst);
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merge:{}", items.len()))
            .await
            .is_err()
    );
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    h.fail_send.store(false, Ordering::SeqCst);
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "error-status".into())
            .await?
            .is_empty()
    );
    h.manager
        .send_message(&parent_id, "recover", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;

    // 5. 4 路并发触发：按父串行后仅起 1 轮 System 合并剩余 6 条终态（不含 Running），
    //    绝不发布 Event::UserMessage，保留主 Agent 实际回复，不进 system_queue。
    let user_msgs_before = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count();
    let (r1, r2, r3, r4) = tokio::join!(
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len())),
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len())),
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len())),
        h.manager
            .try_collab_continue(&parent_id, |items| format!("merged-{}", items.len())),
    );
    let results = [r1?, r2?, r3?, r4?];
    let winners: Vec<&Vec<_>> = results.iter().filter(|v| !v.is_empty()).collect();
    assert_eq!(winners.len(), 1);
    assert_eq!(winners[0].len(), 6);
    assert!(winners[0].iter().all(|t| t.handled_at.is_some()));
    assert!(
        winners[0]
            .iter()
            .all(|t| t.turn_id != t_running.to_string())
    );

    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(
                e.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
    })
    .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;

    let detail_after = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?;
    let user_msgs_after: Vec<&str> = detail_after
        .events
        .iter()
        .filter_map(|e| match &e.event {
            Event::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_msgs_after.len(),
        user_msgs_before,
        "协作自动继续不得将内部提示写进 UserMessage"
    );
    assert!(
        !user_msgs_after.iter().any(|t| t.contains("merged-6")),
        "内部续跑提示不得出现在用户聊天正文中"
    );
    assert!(
        detail_after
            .events
            .iter()
            .any(|e| matches!(&e.event, Event::TextDelta { text } if text == "out:merged-6")),
        "主 Agent 对协作继续的实际答复必须保留"
    );

    // 6. 全部已处理后绝不再唤醒；正常手动消息与独立系统提醒（定时器/后台任务）行为保持不变。
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "never-again".into())
            .await?
            .is_empty()
    );
    assert_eq!(
        h.sent
            .lock()
            .await
            .iter()
            .filter(|s| s.as_str() == "merged-6")
            .count(),
        1
    );
    if let Some(live) = h.manager.lives.lock().await.get(&parent_id).cloned() {
        assert!(live.inner.lock().await.system_queue.is_empty());
    }

    h.manager
        .send_message(&parent_id, "manual-after-collab", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    assert!(
        !h.manager
            .send_system_message(&parent_id, "timer-reminder".into())
            .await?
    );
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    let final_user_msgs: Vec<String> = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?
        .events
        .into_iter()
        .filter_map(|e| match e.event {
            Event::UserMessage { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(final_user_msgs.iter().any(|t| t == "manual-after-collab"));
    assert!(final_user_msgs.iter().any(|t| t == "timer-reminder"));
    Ok(())
}

#[tokio::test]
async fn all_eight_turns_handled_triggers_zero_wakeup_and_bounds_driver_prompt() -> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, c1) = create_parent_and_child(&h, "子1").await?;
    let c2 = create_child(&h, &parent_id, "子2", "mock-a", PermissionMode::Auto).await?;
    let c3 = create_child(&h, &parent_id, "子3", "mock-a", PermissionMode::Auto).await?;
    let c4 = create_child(&h, &parent_id, "子4", "mock-a", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    // 主会话忙时 4 项各完成 2 轮（共 8 轮，刻意使用相同正文验证去重按 turn_id 而非字符串）。
    h.manager
        .send_message(&parent_id, "[BLOCK]", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(parent_id.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    let mut turn_ids = Vec::new();
    for cid in [&c1, &c2, &c3, &c4] {
        for _ in 0..2 {
            let tid = Uuid::new_v4();
            h.manager
                .dispatch_collab_turn(&parent_id, cid, tid, "same-payload")
                .await?;
            wait_turn_finished(&mut rx, cid, Some(&tid.to_string())).await?;
            turn_ids.push(tid.to_string());
        }
    }
    assert_eq!(turn_ids.len(), 8);
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, &turn_ids)
            .await?,
        8
    );

    // 主会话恢复空闲：4 项 8 轮已全部处理，额外唤醒必须为 0 且不进 system_queue。
    h.manager
        .respond_approval(&parent_id, "ap-1", mesh_protocol::ApprovalDecision::Allow)
        .await?;
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    let sent_before = h.sent.lock().await.len();
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "must-not-wake".into())
            .await?
            .is_empty()
    );
    assert_eq!(h.sent.lock().await.len(), sent_before);
    if let Some(live) = h.manager.lives.lock().await.get(&parent_id).cloned() {
        assert!(live.inner.lock().await.system_queue.is_empty());
    }

    // 新到 2 轮未处理终态：撤权期间不唤醒不消费；截断时仅确认可见轮次、零可见轮次绝不空唤醒。
    let (t9, t10) = (Uuid::new_v4(), Uuid::new_v4());
    for tid in [t9, t10] {
        h.manager
            .dispatch_collab_turn(&parent_id, &c1, tid, "same-payload")
            .await?;
        wait_turn_finished(&mut rx, &c1, Some(&tid.to_string())).await?;
    }
    set_delegated(&h.store, BTreeMap::new()).await?;
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| format!("revoked:{t9}"))
            .await?
            .is_empty()
    );
    assert_eq!(
        h.manager
            .list_collab_turns(&parent_id, None, true)
            .await?
            .len(),
        2
    );
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;

    let user_before = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count();
    assert!(
        h.manager
            .try_collab_continue(&parent_id, |_| "甲".repeat(20_000))
            .await?
            .is_empty(),
        "超长截断后无任何可见 turn_id 时不得空唤醒或消费轮次"
    );
    assert_eq!(
        h.manager
            .list_collab_turns(&parent_id, None, true)
            .await?
            .len(),
        2
    );

    let consumed = h
        .manager
        .try_collab_continue(&parent_id, |_| {
            format!("t9={t9} {} t10={t10}", "甲".repeat(16_500))
        })
        .await?;
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].turn_id, t9.to_string());
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    let rem = h.manager.list_collab_turns(&parent_id, None, true).await?;
    assert_eq!(rem.len(), 1);
    assert_eq!(rem[0].turn_id, t10.to_string());

    let delivered = h
        .sent
        .lock()
        .await
        .last()
        .cloned()
        .ok_or("缺少送交驱动的续跑文本")?;
    assert!(delivered.chars().count() <= 16_001);
    assert!(delivered.ends_with('…'));
    let user_after = h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
        .await?
        .events
        .iter()
        .filter(|e| matches!(e.event, Event::UserMessage { .. }))
        .count();
    assert_eq!(user_after, user_before);
    Ok(())
}
