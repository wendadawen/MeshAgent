//! 桌面通知槽位池与 macOS 点击宽限路由单元测试。

use super::*;
use mesh_protocol::{PermissionMode, ProviderKind, Session, SessionStatus};
use std::collections::BTreeMap;
use tokio::time::timeout;

fn must_allocate(
    slots: &mut NotificationSlots,
    target: Option<&NotifyTarget>,
) -> (Allocation, Option<i32>) {
    slots
        .allocate(target)
        .unwrap_or_else(|| panic!("测试槽位分配失败: {target:?}"))
}

fn alloc(
    slots: &mut NotificationSlots,
    h: &str,
    s: &str,
    k: NotifyTargetKind,
    r: Option<&str>,
) -> (Allocation, Option<i32>) {
    must_allocate(slots, Some(&target(h, s, k, r)))
}

fn target(hub: &str, session: &str, kind: NotifyTargetKind, req: Option<&str>) -> NotifyTarget {
    NotifyTarget {
        hub_id: hub.into(),
        session_id: Some(session.into()),
        kind,
        turn_id: None,
        request_id: req.map(str::to_owned),
    }
}

fn sample_session(id: &str, archived: bool, unread: bool) -> Session {
    Session {
        id: id.into(),
        title: "t".into(),
        provider: ProviderKind::Mock,
        model: "m".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: BTreeMap::new(),
        cwd: None,
        permission: PermissionMode::Auto,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived,
        unread,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        pending_summary: None,
        created_at: 0,
        updated_at: 0,
    }
}

#[test]
fn informational_never_overwrites_same_session_decision_and_events_dismiss_unread() {
    let mut slots = NotificationSlots::default();
    let (mut q, _) = alloc(
        &mut slots,
        "h1",
        "s1",
        NotifyTargetKind::Question,
        Some("q-1"),
    );
    let (mut done, displaced_done) = alloc(&mut slots, "h1", "s1", NotifyTargetKind::Done, None);
    assert_ne!(done.index, q.index);
    assert_eq!(displaced_done, None);
    assert!(matches!(
        q.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let (failed, displaced_failed) = alloc(&mut slots, "h1", "s1", NotifyTargetKind::Failed, None);
    assert_eq!(failed.index, done.index);
    assert_eq!(displaced_failed, Some(done.plugin_id()));
    assert!(matches!(
        done.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));

    // SessionUpdated(unread=false) 只撤回信息类通知，保留同会话未决提问。
    let read_env = EventEnvelope {
        seq: 1,
        ts: 0,
        session_id: None,
        event: Event::SessionUpdated {
            session: Box::new(sample_session("s1", false, false)),
        },
    };
    assert_eq!(
        slots.handle_events("h1", &[read_env]),
        vec![failed.plugin_id()]
    );
    assert!(matches!(
        q.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    // 归档事件撤回整条会话的全部通知（含待决提问）。
    let archived_env = EventEnvelope {
        seq: 2,
        ts: 0,
        session_id: None,
        event: Event::SessionUpdated {
            session: Box::new(sample_session("s1", true, false)),
        },
    };
    assert_eq!(
        slots.handle_events("h1", &[archived_env]),
        vec![q.plugin_id()]
    );
    assert!(matches!(
        q.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
}

#[test]
fn slots_evict_informational_before_approvals_and_clear_hub_returns_ids() {
    let mut slots = NotificationSlots::default();
    let (mut ap, _) = alloc(
        &mut slots,
        "hub",
        "s-ap",
        NotifyTargetKind::Approval,
        Some("req-1"),
    );
    let (mut first_done, _) = alloc(&mut slots, "hub", "s-done-0", NotifyTargetKind::Done, None);
    for i in 1..(MAX_ACTIVE_NOTIFICATIONS - 1) {
        assert_eq!(
            alloc(
                &mut slots,
                "hub",
                &format!("s-done-{i}"),
                NotifyTargetKind::Done,
                None
            )
            .0
            .index,
            i + 1
        );
    }
    let (overflow, displaced) = alloc(
        &mut slots,
        "hub",
        "s-done-overflow",
        NotifyTargetKind::Done,
        None,
    );
    assert_eq!(overflow.index, first_done.index);
    assert_eq!(displaced, Some(first_done.plugin_id()));
    assert!(matches!(
        first_done.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    assert!(matches!(
        ap.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(slots.clear_hub("hub").len(), MAX_ACTIVE_NOTIFICATIONS);
}

#[tokio::test]
async fn dismiss_informational_preserves_ready_and_in_flight_tap_delivery()
-> Result<(), Box<dyn std::error::Error>> {
    let mut slots = NotificationSlots::default();
    // 1. response 已就绪时与 Focused(true) -> dismiss_informational() 并发，优先消费 response 且 complete 返回 true。
    let (mut ready_alloc, _) = alloc(&mut slots, "h1", "s1", NotifyTargetKind::Done, None);
    let (ready_sent_tx, ready_sent_rx) = oneshot::channel();
    let (ready_go_tx, ready_go_rx) = oneshot::channel();
    let ready_task = tokio::spawn(async move {
        ready_alloc
            .deliver(
                std::future::ready(true),
                async {
                    let _ = ready_sent_tx.send(());
                    let _ = ready_go_rx.await;
                    Some(std::future::ready("ready-click"))
                },
                async {},
                || std::future::ready(()),
            )
            .await
            .map(|val| (val, ready_alloc))
    });
    timeout(Duration::from_secs(2), ready_sent_rx).await??;
    let _ = slots.dismiss_informational();
    let _ = ready_go_tx.send(());
    let (val, ready_alloc) = timeout(Duration::from_secs(2), ready_task)
        .await??
        .ok_or("已就绪 response 不应被 dismiss_informational 吞掉")?;
    assert_eq!(val, "ready-click");
    assert!(slots.complete(&ready_alloc));

    // 2. dismiss_informational 先于点击回调到达，在宽限期内到达的 response 仍能完成路由。
    let (mut alloc2, _) = alloc(&mut slots, "h1", "s2", NotifyTargetKind::Done, None);
    let (sent_tx, sent_rx) = oneshot::channel();
    let (resp_tx, resp_rx) = oneshot::channel();
    let (grace_tx, grace_rx) = oneshot::channel();
    let (closed_tx, closed_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let res = alloc2
            .deliver(
                std::future::ready(true),
                async {
                    let _ = sent_tx.send(());
                    Some(async move { resp_rx.await.ok() })
                },
                async {
                    let _ = closed_tx.send(());
                },
                move || async {
                    let _ = grace_rx.await;
                },
            )
            .await;
        (res, alloc2)
    });
    timeout(Duration::from_secs(2), sent_rx).await??;
    let _ = slots.dismiss_informational();
    timeout(Duration::from_secs(2), closed_rx).await??;
    let _ = resp_tx.send("clicked");
    let (res, alloc2) = timeout(Duration::from_secs(2), task).await??;
    assert_eq!(res, Some(Some("clicked")));
    assert!(slots.complete(&alloc2));
    let _ = grace_tx.send(());

    // 3. clear_hub 必须清空短时宽限映射，阻断后续点击路由。
    let (mut alloc3, _) = alloc(&mut slots, "h2", "s3", NotifyTargetKind::Done, None);
    let _ = slots.dismiss_informational();
    let _ = slots.clear_hub("h2");
    assert!(!slots.complete(&alloc3));
    assert!(matches!(
        alloc3.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    Ok(())
}

#[tokio::test]
async fn clearing_during_send_waits_for_receipt_then_closes_before_reuse()
-> Result<(), Box<dyn std::error::Error>> {
    let mut slots = NotificationSlots::default();
    let (mut old, _) = alloc(&mut slots, "hub", "s", NotifyTargetKind::Done, None);
    let (submitted, started) = oneshot::channel();
    let (accept, accepted) = oneshot::channel();
    let (closed, mut closure) = oneshot::channel();
    let task = tokio::spawn(async move {
        old.deliver(
            std::future::ready(true),
            async {
                let _ = submitted.send(());
                accepted.await.ok()?;
                Some(std::future::pending::<()>())
            },
            async {
                let _ = closed.send(());
            },
            || std::future::ready(()),
        )
        .await
    });
    timeout(Duration::from_secs(2), async {
        started.await?;
        let _ = slots.clear_hub("hub");
        let (mut new, _) = must_allocate(&mut slots, None);
        assert!(new.lane.try_lock().is_err());
        let _ = accept.send(());
        let result = new
            .deliver(
                std::future::ready(true),
                async {
                    assert_eq!(closure.try_recv(), Ok(()));
                    Some(std::future::ready(42))
                },
                async {},
                || std::future::ready(()),
            )
            .await;
        assert_eq!(result, Some(42));
        assert_eq!(task.await?, None);
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn dismiss_grace_starts_lazily_after_soft_dismiss_even_after_long_dwell()
-> Result<(), Box<dyn std::error::Error>> {
    tokio::time::pause();
    let mut slots = NotificationSlots::default();
    let grace = Duration::from_millis(500);

    // 通知停留 5s 后才触发 soft_dismiss，10ms 后到达的点击仍须命中完整宽限并成功路由。
    let (mut first_alloc, _) = alloc(&mut slots, "h1", "s1", NotifyTargetKind::Done, None);
    let (sent_tx, sent_rx) = oneshot::channel();
    let (closed_tx, closed_rx) = oneshot::channel();
    let (resp_tx, resp_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let res = first_alloc
            .deliver(
                std::future::ready(true),
                async {
                    let _ = sent_tx.send(());
                    Some(async move { resp_rx.await.ok() })
                },
                async {
                    let _ = closed_tx.send(());
                },
                move || tokio::time::sleep(grace), // allow-sleep: 虚拟时钟验证惰性宽限起表
            )
            .await;
        (res, first_alloc)
    });
    sent_rx.await?;
    tokio::time::advance(Duration::from_secs(5)).await;
    let _ = slots.dismiss_informational();
    closed_rx.await?;
    tokio::time::advance(Duration::from_millis(10)).await;
    let _ = resp_tx.send("late-click");
    let (res, done_alloc) = task.await?;
    assert_eq!(res, Some(Some("late-click")));
    assert!(slots.complete(&done_alloc));

    // 超出宽限时长后不再路由迟到点击。
    let (mut expired, _) = alloc(&mut slots, "h1", "s2", NotifyTargetKind::Done, None);
    let (sent2_tx, sent2_rx) = oneshot::channel();
    let (closed2_tx, closed2_rx) = oneshot::channel();
    let task2 = tokio::spawn(async move {
        expired
            .deliver(
                std::future::ready(true),
                async {
                    let _ = sent2_tx.send(());
                    Some(std::future::pending::<&'static str>())
                },
                async {
                    let _ = closed2_tx.send(());
                },
                move || tokio::time::sleep(grace), // allow-sleep: 虚拟时钟验证宽限超时退出
            )
            .await
    });
    sent2_rx.await?;
    tokio::time::advance(Duration::from_secs(5)).await;
    let _ = slots.dismiss_informational();
    closed2_rx.await?;
    tokio::time::advance(Duration::from_millis(600)).await;
    assert_eq!(task2.await?, None);
    Ok(())
}

#[test]
fn plugin_slot_guards_clear_generation_remove_by_id_complete_by_key_and_session_grace() {
    let mut slots = NotificationSlots::default();
    assert_eq!(slots.clear_generation(), 0);

    // 1. 活跃槽位按 plugin_id 只能消费一次；不存在或重复点击一律拒绝。
    let (alloc_a, _) = alloc(
        &mut slots,
        "h1",
        "s1",
        NotifyTargetKind::Approval,
        Some("req-1"),
    );
    assert!(slots.is_allocation_active(&alloc_a));
    assert!(slots.remove_by_plugin_id(alloc_a.plugin_id()));
    assert!(!slots.is_allocation_active(&alloc_a));
    assert!(!slots.remove_by_plugin_id(alloc_a.plugin_id()));
    assert!(!slots.remove_by_plugin_id(999_999));

    // 2. dismiss_informational 后仍在短时宽限表内允许单次点击消费；按会话撤回须同步清宽限表。
    let (alloc_b, _) = alloc(&mut slots, "h1", "s2", NotifyTargetKind::Done, None);
    let (mut alloc_c, _) = alloc(&mut slots, "h1", "s3", NotifyTargetKind::Done, None);
    let (mut alloc_d, _) = alloc(&mut slots, "h1", "s4", NotifyTargetKind::Done, None);
    let _ = slots.dismiss_informational();
    assert!(!slots.is_allocation_active(&alloc_b));
    assert!(slots.remove_by_plugin_id(alloc_b.plugin_id()));
    assert!(!slots.remove_by_plugin_id(alloc_b.plugin_id()));

    // dismiss_session / dismiss_session_informational 精准清理对应会话宽限项并触发硬取消，不影响其他会话。
    let _ = slots.dismiss_session("h1", "s3");
    assert!(!slots.remove_by_plugin_id(alloc_c.plugin_id()));
    assert!(matches!(
        alloc_c.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    let _ = slots.dismiss_session_informational("h1", "s4");
    assert!(!slots.complete(&alloc_d));
    assert!(matches!(
        alloc_d.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));

    // 3. complete_by_key 仅回收匹配代次，不误杀同槽位复用的新通知。
    let (old_key, _) = alloc(&mut slots, "h2", "s5", NotifyTargetKind::Done, None);
    let (old_idx, old_gen) = (old_key.index, old_key.generation);
    let (new_key, _) = alloc(&mut slots, "h2", "s5", NotifyTargetKind::Failed, None);
    assert_eq!(new_key.index, old_idx);
    slots.complete_by_key(old_idx, old_gen);
    assert!(slots.is_allocation_active(&new_key));
    slots.complete_by_key(new_key.index, new_key.generation);
    assert!(!slots.is_allocation_active(&new_key));

    // 4. clear_hub 递增 clear_generation。
    let before = slots.clear_generation();
    let _ = slots.clear_hub("h2");
    assert_eq!(slots.clear_generation(), before.wrapping_add(1));
}

#[test]
fn resolved_events_distinguish_kind_and_do_not_cross_dismiss_without_session_id() {
    let mut slots = NotificationSlots::default();
    let (ap, _) = alloc(
        &mut slots,
        "h1",
        "s1",
        NotifyTargetKind::Approval,
        Some("same-id"),
    );
    let (q, _) = alloc(
        &mut slots,
        "h1",
        "s2",
        NotifyTargetKind::Question,
        Some("same-id"),
    );
    // session_id=None 不得跨会话误撤回任何会话级通知。
    let no_sid = EventEnvelope {
        seq: 1,
        ts: 0,
        session_id: None,
        event: Event::ApprovalResolved {
            approval_id: "same-id".into(),
            decision: mesh_protocol::ApprovalDecision::Allow,
        },
    };
    assert!(slots.handle_events("h1", &[no_sid]).is_empty());
    assert!(slots.is_allocation_active(&ap));
    assert!(slots.is_allocation_active(&q));

    // kind 不匹配时，即使同会话同 request_id 也不得互相误撤回。
    let q_wrong_kind = EventEnvelope {
        seq: 2,
        ts: 0,
        session_id: Some("s1".into()),
        event: Event::QuestionResolved {
            question_id: "same-id".into(),
            answer: "ok".into(),
            resolved_by: mesh_protocol::DecisionActor::default(),
        },
    };
    assert!(slots.handle_events("h1", &[q_wrong_kind]).is_empty());
    assert!(slots.is_allocation_active(&ap));
    assert!(slots.is_allocation_active(&q));

    let ap_wrong_kind = EventEnvelope {
        seq: 3,
        ts: 0,
        session_id: Some("s2".into()),
        event: Event::ApprovalResolved {
            approval_id: "same-id".into(),
            decision: mesh_protocol::ApprovalDecision::Allow,
        },
    };
    assert!(slots.handle_events("h1", &[ap_wrong_kind]).is_empty());
    assert!(slots.is_allocation_active(&ap));
    assert!(slots.is_allocation_active(&q));

    // 仅会话与类型同时匹配时才精确撤回对应通知。
    let ap_resolved = EventEnvelope {
        seq: 4,
        ts: 0,
        session_id: Some("s1".into()),
        event: Event::ApprovalResolved {
            approval_id: "same-id".into(),
            decision: mesh_protocol::ApprovalDecision::Allow,
        },
    };
    assert_eq!(
        slots.handle_events("h1", &[ap_resolved]),
        vec![ap.plugin_id()]
    );
    assert!(slots.is_allocation_active(&q));

    let q_resolved = EventEnvelope {
        seq: 5,
        ts: 0,
        session_id: Some("s2".into()),
        event: Event::QuestionResolved {
            question_id: "same-id".into(),
            answer: "ok".into(),
            resolved_by: mesh_protocol::DecisionActor::default(),
        },
    };
    assert_eq!(
        slots.handle_events("h1", &[q_resolved]),
        vec![q.plugin_id()]
    );
}

#[test]
fn allocate_prefers_free_slots_over_recent_informational_grace_slot() {
    let mut slots = NotificationSlots::default();
    let (grace_alloc, _) = alloc(&mut slots, "h1", "s1", NotifyTargetKind::Done, None);
    assert_eq!(grace_alloc.index, 0);
    let _ = slots.dismiss_informational();
    let (next_alloc, _) = alloc(&mut slots, "h1", "s2", NotifyTargetKind::Done, None);
    assert_ne!(next_alloc.index, grace_alloc.index);
    assert!(
        slots.complete(&grace_alloc),
        "槽位 0 的点击宽限记录必须保留"
    );
}

#[test]
fn decision_kind_isolation_full_approval_protection_trim_and_reuse_grace() {
    let mut slots = NotificationSlots::default();
    let (mut ap, _) = alloc(
        &mut slots,
        "h1",
        "s0",
        NotifyTargetKind::Approval,
        Some("a0"),
    );
    let (q, disp) = alloc(
        &mut slots,
        "h1",
        "s0",
        NotifyTargetKind::Question,
        Some("q0"),
    );
    assert_ne!(q.index, ap.index);
    assert_eq!(disp, None);
    assert!(slots.is_allocation_active(&ap));
    assert!(matches!(
        ap.hard_cancel.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    for i in 1..4 {
        let _ = alloc(
            &mut slots,
            "h1",
            &format!("s{i}"),
            NotifyTargetKind::Approval,
            Some(&format!("a{i}")),
        );
    }
    let low = target("h1", "s-low", NotifyTargetKind::Done, None);
    assert!(slots.allocate(Some(&low)).is_none());
    assert!(slots.is_allocation_active(&ap));

    let mut s2 = NotificationSlots::default();
    let (info, _) = alloc(&mut s2, "h1", "s1", NotifyTargetKind::Done, None);
    let read_env = EventEnvelope {
        seq: 1,
        ts: 0,
        session_id: None,
        event: Event::SessionUpdated {
            session: Box::new(sample_session(" s1 ", false, false)),
        },
    };
    assert_eq!(s2.handle_events("h1", &[read_env]), vec![info.plugin_id()]);

    let mut s3 = NotificationSlots::default();
    let (old_info, _) = alloc(&mut s3, "h1", "s0", NotifyTargetKind::Done, None);
    let _ = s3.dismiss_informational();
    for i in 0..MAX_ACTIVE_NOTIFICATIONS {
        let _ = alloc(
            &mut s3,
            "h1",
            &format!("new-{i}"),
            NotifyTargetKind::Done,
            None,
        );
    }
    assert!(s3.complete(&old_info));

    #[cfg(target_os = "macos")]
    {
        let (a, _) = must_allocate(&mut s3, None);
        assert!(
            a.notification_id()
                .starts_with(&macos_notification_prefix())
        );
        assert!(s3.has_active_id(&a.notification_id()));
        assert!(!s3.has_active_id("mesh-notify-0"));
    }
}
