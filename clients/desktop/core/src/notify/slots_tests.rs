use super::*;
use mesh_protocol::{ApprovalDecision, DecisionActor};

fn target(
    hub: &str,
    session: Option<&str>,
    kind: NotifyTargetKind,
    req: Option<&str>,
) -> NotifyTarget {
    NotifyTarget {
        hub_id: hub.to_owned(),
        session_id: session.map(str::to_owned),
        kind,
        turn_id: None,
        request_id: req.map(str::to_owned),
    }
}

fn envelope(session_id: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq: 1,
        session_id: session_id.map(str::to_owned),
        ts: 0,
        event,
    }
}

#[test]
fn done_does_not_overwrite_pending_approval_and_info_cannot_evict_full_decisions() {
    let mut slots = NotificationSlots::default();
    let app = target("h1", Some("s1"), NotifyTargetKind::Approval, Some("a1"));
    let (app_id, evicted) = slots.allocate(Some(&app)).unwrap();
    assert!(evicted.is_none());

    // 同会话 Done 不得覆写待决 Approval
    let done = target("h1", Some("s1"), NotifyTargetKind::Done, None);
    let (done_id, evicted) = slots.allocate(Some(&done)).unwrap();
    assert!(evicted.is_none());
    assert_ne!(done_id, app_id);

    // 占满全部 5 个待决槽位后，信息类通知被拒绝而非淘汰审批
    let mut full = NotificationSlots::default();
    for i in 0..MAX_ACTIVE_NOTIFICATIONS {
        let sid = format!("s{i}");
        let req = format!("a{i}");
        let t = target("h1", Some(&sid), NotifyTargetKind::Approval, Some(&req));
        assert!(full.allocate(Some(&t)).is_some());
    }
    let extra_done = target("h1", Some("s99"), NotifyTargetKind::Done, None);
    assert!(full.allocate(Some(&extra_done)).is_none());
}

#[test]
fn dismiss_informational_keeps_click_grace_and_events_dismiss_resolved_requests() {
    let mut slots = NotificationSlots::default();
    let done = target("h1", Some("s0"), NotifyTargetKind::Done, None);
    let app = target("h1", Some("s1"), NotifyTargetKind::Approval, Some("a1"));
    let (done_id, _) = slots.allocate(Some(&done)).unwrap();
    let (app_id, _) = slots.allocate(Some(&app)).unwrap();

    // 获焦只撤回信息类，审批保留；且被撤回信息类仍可在宽限期内路由点击一次
    let dismissed = slots.dismiss_informational();
    assert_eq!(dismissed, vec![done_id.clone()]);
    assert!(slots.remove_by_id(&done_id));
    assert!(!slots.remove_by_id(&done_id));

    // 审批被远端解决事件撤回
    let evs = vec![envelope(
        Some("s1"),
        Event::ApprovalResolved {
            approval_id: "a1".into(),
            decision: ApprovalDecision::Allow,
        },
    )];
    assert_eq!(slots.dismiss_for_events("h1", &evs), vec![app_id]);

    // 提问被远端回答事件撤回
    let (q_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s2"),
            NotifyTargetKind::Question,
            Some("q1"),
        )))
        .unwrap();
    let q_evs = vec![envelope(
        Some("s2"),
        Event::QuestionResolved {
            question_id: "q1".into(),
            answer: "ok".into(),
            resolved_by: DecisionActor::Human,
        },
    )];
    assert_eq!(slots.dismiss_for_events("h1", &q_evs), vec![q_id]);

    // 回合异常结束撤回残留决策通知
    let (q2_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s3"),
            NotifyTargetKind::Question,
            Some("q2"),
        )))
        .unwrap();
    let fin_evs = vec![envelope(
        Some("s3"),
        Event::TurnFinished {
            turn_id: "t1".into(),
            ok: false,
            interrupted: true,
            error: None,
            duration_ms: 0,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
            suppress_notify: false,
            git_base_sha: None,
            git_head_sha: None,
            unseen_steers: Vec::new(),
        },
    )];
    assert_eq!(slots.dismiss_for_events("h1", &fin_evs), vec![q2_id]);
}

pub(super) fn turn_finished(ok: bool, interrupted: bool) -> Event {
    Event::TurnFinished {
        turn_id: "t1".into(),
        ok,
        interrupted,
        error: None,
        duration_ms: 0,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    }
}

pub(super) fn seq_envelope(seq: u64, session_id: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq,
        session_id: session_id.map(str::to_owned),
        ts: 0,
        event,
    }
}

#[test]
fn allocate_blocks_archived_session_and_resolved_request_and_tracks_seq_and_deferred() {
    let mut slots = NotificationSlots::default();
    let req_sync = mesh_protocol::QuestionRequest {
        id: "qs".into(),
        session_id: "s1".into(),
        items: vec![],
        deferred: false,
        awaiting_parent: false,
        created_at: 0,
    };
    let req_async = mesh_protocol::QuestionRequest {
        id: "qa".into(),
        session_id: "s-async".into(),
        deferred: true,
        ..req_sync.clone()
    };
    slots.dismiss_for_events(
        "h1",
        &[
            seq_envelope(
                10,
                Some("s1"),
                Event::QuestionRequested { request: req_sync },
            ),
            seq_envelope(
                11,
                Some("s-async"),
                Event::QuestionRequested { request: req_async },
            ),
        ],
    );
    let (qs_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s1"),
            NotifyTargetKind::Question,
            Some("qs"),
        )))
        .unwrap();
    let (qa_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s-async"),
            NotifyTargetKind::Question,
            Some("qa"),
        )))
        .unwrap();

    // 低于 last_seen_seq 的旧事件必须被忽略，不得误撤新通知。
    assert!(
        slots
            .dismiss_for_events(
                "h1",
                &[seq_envelope(5, Some("s1"), turn_finished(false, true))]
            )
            .is_empty()
    );

    // 正常完成回合应撤回非异步提问 qs，保留异步提问 qa。
    let dismissed = slots.dismiss_for_events(
        "h1",
        &[
            seq_envelope(12, Some("s1"), turn_finished(true, false)),
            seq_envelope(13, Some("s-async"), turn_finished(true, false)),
        ],
    );
    assert_eq!(dismissed, vec![qs_id]);

    // 断流对账应撤回快照前已存在且不在 ListPending 中的 qa，但绝不误杀往返期间新到达的通知与 deferred 标志。
    let snapshot = slots.begin_stream_lag("h1", 20);
    let late_q = mesh_protocol::QuestionRequest {
        id: "q-late".into(),
        session_id: "s-late".into(),
        items: vec![],
        deferred: true,
        awaiting_parent: false,
        created_at: 0,
    };
    slots.dismiss_for_events(
        "h1",
        &[seq_envelope(
            20,
            Some("s-late"),
            Event::QuestionRequested { request: late_q },
        )],
    );
    let (late_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s-late"),
            NotifyTargetKind::Question,
            Some("q-late"),
        )))
        .unwrap();
    let reconciled = slots.reconcile_pending("h1", &snapshot, &HashSet::new(), &HashSet::new());
    assert_eq!(reconciled, vec![qa_id]);
    assert!(
        slots
            .allocate(Some(&target(
                "h1",
                Some("s-async"),
                NotifyTargetKind::Question,
                Some("qa")
            )))
            .is_none()
    );
    assert_eq!(
        slots
            .guard
            .has_question_deferred_entry("h1", Some("s-late"), "q-late"),
        Some(true)
    );
    // 往返期间新到达的 q-late 既未被撤回，正常完成回合时也仍保留 deferred=true 不被误撤。
    assert!(
        slots
            .dismiss_for_events(
                "h1",
                &[seq_envelope(21, Some("s-late"), turn_finished(true, false))]
            )
            .is_empty()
    );
    assert!(slots.remove_by_id(&late_id));

    // 已解决的审批与已归档会话不得在后续 show 中弹出幽灵通知。
    slots.dismiss_for_events(
        "h1",
        &[
            seq_envelope(
                21,
                Some("s2"),
                Event::ApprovalResolved {
                    approval_id: "a-done".into(),
                    decision: ApprovalDecision::Allow,
                },
            ),
            seq_envelope(
                22,
                Some("s-arch"),
                Event::SessionUpdated {
                    session: Box::new(mesh_protocol::Session {
                        id: "s-arch".into(),
                        title: "archived".into(),
                        provider: mesh_protocol::ProviderKind::Mock,
                        model: "mock".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                        agent_models: std::collections::BTreeMap::new(),
                        cwd: Some("/tmp".into()),
                        permission: mesh_protocol::PermissionMode::Auto,
                        status: mesh_protocol::SessionStatus::Idle,
                        external_id: None,
                        parent_id: None,
                        archived: true,
                        unread: false,
                        pinned_at: None,
                        context_used: None,
                        context_limit: 0,
                        auto_compact_threshold: None,
                        process_alive: false,
                        active_bg_tasks: 0,
                        running_commands: 0,
                        pending_summary: None,
                        created_at: 0,
                        updated_at: 0,
                        last_user_message_at: 0,
                    }),
                },
            ),
        ],
    );
    assert!(
        slots
            .allocate(Some(&target(
                "h1",
                Some("s2"),
                NotifyTargetKind::Approval,
                Some("a-done")
            )))
            .is_none()
    );
    assert!(
        slots
            .allocate(Some(&target(
                "h1",
                Some("s-arch"),
                NotifyTargetKind::Done,
                None
            )))
            .is_none()
    );
}

#[test]
fn tracked_state_evicts_oldest_fifo_instead_of_clearing_all() {
    let mut guard = SlotGuardState::default();
    for i in 0..=256 {
        let sid = format!("s-{i}");
        let req = format!("r-{i}");
        let qid = format!("q-{i}");
        guard.mark_archived("h1", &sid);
        guard.mark_resolved("h1", Some(&sid), DecisionKind::Approval, &req);
        guard.mark_requested("h1", Some(&sid), DecisionKind::Question, &qid, Some(true));
    }
    // 第 0 条（最老）应被 FIFO 淘汰，第 1..=256 条仍全部保留，绝不全量清空击穿防护。
    assert!(!guard.is_archived("h1", "s-0"));
    assert!(guard.is_archived("h1", "s-1"));
    assert!(guard.is_archived("h1", "s-256"));
    assert!(!guard.is_resolved("h1", Some("s-0"), DecisionKind::Approval, "r-0"));
    assert!(guard.is_resolved("h1", Some("s-1"), DecisionKind::Approval, "r-1"));
    assert!(guard.is_resolved("h1", Some("s-256"), DecisionKind::Approval, "r-256"));
    assert_eq!(
        guard.has_question_deferred_entry("h1", Some("s-0"), "q-0"),
        None
    );
    assert_eq!(
        guard.has_question_deferred_entry("h1", Some("s-1"), "q-1"),
        Some(true)
    );
    assert_eq!(
        guard.has_question_deferred_entry("h1", Some("s-256"), "q-256"),
        Some(true)
    );
}

#[test]
fn reconcile_pending_preserves_reused_question_and_approval_with_newer_request_gen() {
    let mut slots = NotificationSlots::default();
    let old_q = mesh_protocol::QuestionRequest {
        id: "q-reuse".into(),
        session_id: "s1".into(),
        items: vec![],
        deferred: true,
        awaiting_parent: false,
        created_at: 0,
    };
    let old_a = mesh_protocol::ApprovalRequest {
        id: "a-reuse".into(),
        session_id: "s1".into(),
        tool_name: "shell".into(),
        summary: "run".into(),
        detail: Some("ls".into()),
        created_at: 0,
    };
    slots.dismiss_for_events(
        "h1",
        &[
            seq_envelope(
                1,
                Some("s1"),
                Event::QuestionRequested {
                    request: old_q.clone(),
                },
            ),
            seq_envelope(
                2,
                Some("s1"),
                Event::ApprovalRequested {
                    request: old_a.clone(),
                },
            ),
        ],
    );
    let (old_q_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s1"),
            NotifyTargetKind::Question,
            Some("q-reuse"),
        )))
        .unwrap();
    let (old_a_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s1"),
            NotifyTargetKind::Approval,
            Some("a-reuse"),
        )))
        .unwrap();

    // 断流锁存快照后，ListPending 往返期间同键 (s1, q-reuse) 与 (s1, a-reuse) 重新发起（代际推进），
    // 新弹窗尚未入槽（模拟仍在 spawn_blocking）。
    let snapshot = slots.begin_stream_lag("h1", 10);
    slots.dismiss_for_events(
        "h1",
        &[
            seq_envelope(11, Some("s1"), Event::QuestionRequested { request: old_q }),
            seq_envelope(12, Some("s1"), Event::ApprovalRequested { request: old_a }),
        ],
    );

    // 旧 ListPending 为空：应撤回旧槽位 id_old，但不得 mark_resolved 或抹除新代际的 deferred=true。
    let dismissed = slots.reconcile_pending("h1", &snapshot, &HashSet::new(), &HashSet::new());
    assert!(dismissed.contains(&old_q_id));
    assert!(dismissed.contains(&old_a_id));
    assert_eq!(
        slots
            .guard
            .has_question_deferred_entry("h1", Some("s1"), "q-reuse"),
        Some(true)
    );
    assert!(
        !slots
            .guard
            .is_resolved("h1", Some("s1"), DecisionKind::Question, "q-reuse")
    );
    assert!(
        !slots
            .guard
            .is_resolved("h1", Some("s1"), DecisionKind::Approval, "a-reuse")
    );
    // 新到达的同键通知仍可正常入槽弹窗。
    assert!(
        slots
            .allocate(Some(&target(
                "h1",
                Some("s1"),
                NotifyTargetKind::Question,
                Some("q-reuse"),
            )))
            .is_some()
    );
    assert!(
        slots
            .allocate(Some(&target(
                "h1",
                Some("s1"),
                NotifyTargetKind::Approval,
                Some("a-reuse"),
            )))
            .is_some()
    );
}

#[test]
fn request_gen_eviction_never_matches_none_and_bounded_map_renews_lru() {
    let mut slots = NotificationSlots::default();
    // 1. 无代际槽位（未经过 mark_requested）在断流对账时撤回旧卡片，但绝不把 None == None 判作未变并 mark_resolved。
    let (untracked_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s1"),
            NotifyTargetKind::Approval,
            Some("a-untracked"),
        )))
        .unwrap();
    let snap0 = slots.begin_stream_lag("h1", 1);
    assert!(
        slots
            .reconcile_pending("h1", &snap0, &HashSet::new(), &HashSet::new())
            .contains(&untracked_id)
    );
    assert!(
        !slots
            .guard
            .is_resolved("h1", Some("s1"), DecisionKind::Approval, "a-untracked")
    );

    // 2. 超过 256 项淘汰使 request_gens 回到 None 后，不得把旧快照与当前误判为 0 == 0；mark_resolved 同时回收 request_gens。
    slots
        .guard
        .mark_requested("h1", Some("s1"), DecisionKind::Question, "q-0", Some(true));
    let (q0_id, _) = slots
        .allocate(Some(&target(
            "h1",
            Some("s1"),
            NotifyTargetKind::Question,
            Some("q-0"),
        )))
        .unwrap();
    let snap = slots.begin_stream_lag("h1", 2);
    for i in 1..=255 {
        let qid = format!("q-{i}");
        slots
            .guard
            .mark_requested("h1", Some("s1"), DecisionKind::Question, &qid, Some(true));
    }
    // LRU 续期：刷新 q-0 将其移至队尾，随后再插入 q-256 时应淘汰 q-1 而保留 q-0。
    slots
        .guard
        .mark_requested("h1", Some("s1"), DecisionKind::Question, "q-0", Some(true));
    slots.guard.mark_requested(
        "h1",
        Some("s1"),
        DecisionKind::Question,
        "q-256",
        Some(true),
    );
    assert!(
        slots
            .guard
            .current_request_gen("h1", Some("s1"), DecisionKind::Question, "q-0")
            .is_some()
    );
    assert_eq!(
        slots
            .guard
            .current_request_gen("h1", Some("s1"), DecisionKind::Question, "q-1"),
        None
    );
    assert_eq!(
        slots
            .guard
            .has_question_deferred_entry("h1", Some("s1"), "q-1"),
        None
    );
    assert_eq!(
        slots
            .guard
            .has_question_deferred_entry("h1", Some("s1"), "q-0"),
        Some(true)
    );
    // snap 锁存的是 q-0 的旧代际，续期后不再匹配，因此不误标 resolved。
    assert!(
        slots
            .reconcile_pending("h1", &snap, &HashSet::new(), &HashSet::new())
            .contains(&q0_id)
    );
    assert!(
        !slots
            .guard
            .is_resolved("h1", Some("s1"), DecisionKind::Question, "q-0")
    );
    slots
        .guard
        .mark_resolved("h1", Some("s1"), DecisionKind::Question, "q-256");
    assert_eq!(
        slots
            .guard
            .current_request_gen("h1", Some("s1"), DecisionKind::Question, "q-256"),
        None
    );
}
