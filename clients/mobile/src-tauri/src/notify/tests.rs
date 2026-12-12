use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, DecisionActor, ErrorCode, ErrorPayload, Event,
    EventEnvelope, PermissionMode, ProviderKind, QuestionRequest, QueuedMessage, Reply, Session,
    SessionStatus,
};

use super::{MobileNotifier, NotifyPrefs};

fn session(id: &str, title: &str, parent_id: Option<&str>) -> Session {
    Session {
        id: id.to_owned(),
        title: title.to_owned(),
        provider: ProviderKind::Codex,
        model: "gpt-5.4".to_owned(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_profiles: None,
        handoff_after_seq: None,
        cwd: None,
        permission: PermissionMode::Auto,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: parent_id.map(str::to_owned),
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        process_alive: false,
        created_at: 0,
        updated_at: 0,
    }
}

fn session_with(
    id: &str,
    parent_id: Option<&str>,
    status: SessionStatus,
    archived: bool,
) -> Session {
    let mut s = session(id, id, parent_id);
    s.status = status;
    s.archived = archived;
    s
}

fn queue_ev(ids: &[&str]) -> Event {
    Event::QueueUpdated {
        queue: ids
            .iter()
            .map(|id| QueuedMessage {
                id: (*id).to_owned(),
                text: "续".into(),
                images: Vec::new(),
                queued_at: 1,
            })
            .collect(),
    }
}

fn env(seq: u64, sid: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq,
        ts: seq as i64 * 1000,
        session_id: sid.map(str::to_owned),
        event,
    }
}

fn finish(turn_id: &str, ok: bool, interrupted: bool, detail: Option<&str>) -> Event {
    Event::TurnFinished {
        turn_id: turn_id.to_owned(),
        ok,
        interrupted,
        error: detail.map(|msg| ErrorPayload::new(ErrorCode::TurnFailed, msg)),
        duration_ms: 10,
        wait_ms: 0,
        model: None,
        provider: None,
        external_id: None,
        usage: None,
    }
}

fn approval(id: &str, sid: &str, tool: &str) -> Event {
    Event::ApprovalRequested {
        request: ApprovalRequest {
            id: id.to_owned(),
            session_id: sid.to_owned(),
            tool_name: tool.to_owned(),
            summary: "cmd".to_owned(),
            detail: None,
            created_at: 0,
            history: None,
        },
    }
}

fn question(id: &str, sid: &str, awaiting_parent: bool, deferred: bool) -> Event {
    Event::QuestionRequested {
        request: QuestionRequest {
            id: id.to_owned(),
            session_id: sid.to_owned(),
            prompt: "继续吗？".to_owned(),
            options: Vec::new(),
            items: Vec::new(),
            deferred,
            awaiting_parent,
            created_at: 0,
        },
    }
}

fn escalated(request_id: &str, is_question: bool) -> Event {
    Event::RequestEscalated {
        request_id: request_id.to_owned(),
        is_question,
    }
}

fn note(title: &str, body: &str) -> (String, String) {
    (title.to_owned(), body.to_owned())
}

fn send(
    n: &MobileNotifier,
    hub: &str,
    seq: u64,
    sid: Option<&str>,
    event: Event,
) -> Vec<(String, String)> {
    n.process_envelope(hub, &env(seq, sid, event))
        .into_iter()
        .map(|payload| (payload.title, payload.body))
        .collect()
}

#[test]
fn respects_notify_prefs_and_ignores_interrupted_turns() {
    let n = MobileNotifier::new();
    n.observe_reply(
        "h1",
        &Reply::Session(Box::new(session("m", "主对话", None))),
    );

    assert_eq!(
        send(&n, "h1", 1, Some("m"), finish("t1", true, false, None)),
        vec![note("主对话", "已完成")]
    );
    n.set_prefs(NotifyPrefs {
        done: false,
        failed: true,
        approval: true,
    });
    assert!(send(&n, "h1", 2, Some("m"), finish("t2", true, false, None)).is_empty());
    assert_eq!(
        send(
            &n,
            "h1",
            3,
            Some("m"),
            finish("t3", false, false, Some("权限被拒"))
        ),
        vec![note("主对话", "出错：权限被拒")]
    );
    assert!(send(&n, "h1", 4, Some("m"), finish("t4", false, true, None)).is_empty());
    assert_eq!(
        send(&n, "h1", 5, Some("m"), approval("a1", "m", "Bash")),
        vec![note("主对话", "等待审批：Bash")]
    );
    assert_eq!(
        send(&n, "h1", 6, Some("m"), approval("a2", "m", "")),
        vec![note("主对话", "等待审批")]
    );
}

#[test]
fn suppresses_attached_child_turns_but_keeps_human_requests_and_main_results() {
    let n = MobileNotifier::new();
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![
                session("p1", "主会话", None),
                session("c1", "调研子任务", Some("p1")),
            ],
        },
    );

    assert!(send(&n, "h1", 1, Some("c1"), finish("ct1", true, false, None)).is_empty());
    assert!(
        send(
            &n,
            "h1",
            2,
            Some("c1"),
            finish("ct2", false, false, Some("失败"))
        )
        .is_empty()
    );
    assert_eq!(
        send(&n, "h1", 3, Some("c1"), approval("a1", "c1", "Shell")),
        vec![note("调研子任务", "等待审批：Shell")]
    );
    assert_eq!(
        send(&n, "h1", 4, Some("c1"), question("q1", "c1", false, false)),
        vec![note("调研子任务", "等待回答")]
    );
    assert!(send(&n, "h1", 5, Some("c1"), question("q2", "c1", true, false)).is_empty());
    assert_eq!(
        send(&n, "h1", 6, Some("c1"), escalated("q2", true)),
        vec![note("调研子任务", "子会话提问已上报，需人工回答")]
    );
    assert_eq!(
        send(&n, "h1", 7, Some("p1"), finish("pt1", true, false, None)),
        vec![note("主会话", "已完成")]
    );
}

#[test]
fn notifies_after_child_detaches_and_ignores_stale_reply_events() {
    let n = MobileNotifier::new();
    let child_ev = Event::SessionUpdated {
        session: Box::new(session("c1", "独立候选", Some("p1"))),
    };
    assert!(send(&n, "h1", 1, Some("c1"), child_ev.clone()).is_empty());
    assert!(send(&n, "h1", 2, Some("c1"), finish("old", true, false, None)).is_empty());

    let detached = Event::SessionUpdated {
        session: Box::new(session("c1", "独立候选", None)),
    };
    assert!(send(&n, "h1", 3, Some("c1"), detached).is_empty());
    // 较旧的 Reply::Events 历史快照不能把已脱离会话覆写回子会话。
    n.observe_reply(
        "h1",
        &Reply::Events {
            events: vec![env(1, Some("c1"), child_ev)],
            latest_seq: 3,
        },
    );

    assert!(send(&n, "h1", 4, Some("c1"), finish("old", true, false, None)).is_empty());
    assert_eq!(
        send(&n, "h1", 5, Some("c1"), finish("new", true, false, None)),
        vec![note("独立候选", "已完成")]
    );
}

#[test]
fn never_guesses_from_title_and_never_swallows_unknown_sessions() {
    let n = MobileNotifier::new();
    assert_eq!(
        send(&n, "h1", 1, Some("u1"), finish("t1", true, false, None)),
        vec![note("MeshAgent", "已完成")]
    );
    assert_eq!(
        send(&n, "h1", 2, Some("u1"), question("q1", "u1", false, false)),
        vec![note("MeshAgent", "等待回答")]
    );

    n.observe_reply(
        "h1",
        &Reply::Session(Box::new(session("top", "[子会话] 协作代理", None))),
    );
    assert_eq!(
        send(&n, "h1", 3, Some("top"), finish("t2", true, false, None)),
        vec![note("[子会话] 协作代理", "已完成")]
    );

    n.observe_reply(
        "h1",
        &Reply::Session(Box::new(session("child", "", Some("p1")))),
    );
    assert!(send(&n, "h1", 4, Some("child"), finish("t3", true, false, None)).is_empty());
}

#[test]
fn deduplicates_same_event_and_suppresses_already_resolved_requests() {
    let n = MobileNotifier::new();
    n.observe_reply("h1", &Reply::Session(Box::new(session("s1", "排查", None))));

    assert_eq!(
        send(&n, "h1", 10, Some("s1"), finish("r1", true, false, None)),
        vec![note("排查", "已完成")]
    );
    assert!(send(&n, "h1", 10, Some("s1"), finish("r1", true, false, None)).is_empty());
    assert!(send(&n, "h1", 11, Some("s1"), finish("r1", true, false, None)).is_empty());
    assert_eq!(
        send(&n, "h1", 12, Some("s1"), finish("r2", true, false, None)),
        vec![note("排查", "已完成")]
    );

    assert_eq!(
        send(&n, "h1", 13, Some("s1"), approval("ap1", "s1", "Bash")),
        vec![note("排查", "等待审批：Bash")]
    );
    assert!(send(&n, "h1", 14, Some("s1"), approval("ap1", "s1", "Bash")).is_empty());
    assert!(send(&n, "h1", 15, Some("s1"), escalated("ap1", false)).is_empty());

    assert!(send(&n, "h1", 16, Some("s1"), question("qd", "s1", true, false)).is_empty());
    let resolved = Event::QuestionResolved {
        question_id: "qd".into(),
        answer: "ok".into(),
        resolved_by: DecisionActor::ParentSession,
    };
    assert!(send(&n, "h1", 17, Some("s1"), resolved).is_empty());
    assert!(send(&n, "h1", 18, Some("s1"), escalated("qd", true)).is_empty());
}

#[test]
fn catchup_suppresses_spam_and_summarizes_only_unresolved_human_requests() {
    let n = MobileNotifier::new();
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![
                session("p1", "主会话", None),
                session("c1", "子会话", Some("p1")),
            ],
        },
    );
    assert_eq!(
        send(&n, "h1", 10, Some("p1"), finish("t0", true, false, None)),
        vec![note("主会话", "已完成")]
    );
    n.on_connected("h1", 20);

    let batch = [
        env(11, Some("p1"), approval("ap-done", "p1", "Bash")),
        env(
            12,
            Some("p1"),
            Event::ApprovalResolved {
                approval_id: "ap-done".into(),
                decision: ApprovalDecision::Allow,
                history_source_id: None,
                resolved_by: DecisionActor::Human,
            },
        ),
        env(13, Some("p1"), question("q-sync", "p1", false, false)),
        env(14, Some("p1"), question("q-def", "p1", false, true)),
        env(15, Some("p1"), finish("t-catchup", true, false, None)),
        env(16, Some("c1"), approval("ap-c", "c1", "Edit")),
        env(17, Some("c1"), question("q-esc", "c1", true, false)),
        env(18, Some("c1"), escalated("q-esc", true)),
        env(0, Some("p1"), Event::BgTasksChanged),
        env(19, Some("c1"), finish("ct-catchup", true, false, None)),
    ];
    for item in &batch {
        assert!(n.process_envelope("h1", item).is_empty());
    }

    assert_eq!(
        send(
            &n,
            "h1",
            20,
            Some("p1"),
            Event::TextDelta { text: "ok".into() }
        ),
        vec![note("MeshAgent", "有 1 条待处理的审批或提问")]
    );
    assert!(
        send(
            &n,
            "h1",
            21,
            Some("p1"),
            question("q-def", "p1", false, true)
        )
        .is_empty()
    );
    assert!(
        send(
            &n,
            "h1",
            22,
            Some("p1"),
            finish("t-catchup", true, false, None)
        )
        .is_empty()
    );
}

#[test]
fn preserves_pending_across_interrupted_catchup_lag_and_skipped_target_seq() {
    let n = MobileNotifier::new();
    n.on_connected("h1", 30);
    assert!(send(&n, "h1", 15, Some("s1"), approval("a1", "s1", "Bash")).is_empty());
    n.on_connected("h1", 40);
    assert!(send(&n, "h1", 25, Some("s2"), question("q1", "s2", false, false)).is_empty());
    assert_eq!(
        n.drain_catchups()
            .into_iter()
            .map(|payload| (payload.title, payload.body))
            .collect::<Vec<_>>(),
        vec![note("MeshAgent", "有 2 条待处理的审批或提问")]
    );
    assert!(n.drain_catchups().is_empty());

    // 首次连接有历史 latest_seq 但无回放，直接收到 seq > target_seq 时实时事件正常触发。
    n.on_connected("h2", 50);
    assert_eq!(
        send(&n, "h2", 51, Some("s1"), finish("t1", true, false, None)),
        vec![note("MeshAgent", "已完成")]
    );
}

#[test]
fn isolates_multiple_hubs_switching_and_db_reset() {
    let n = MobileNotifier::new();
    n.observe_reply(
        "ha",
        &Reply::Session(Box::new(session("s1", "A 子任务", Some("p1")))),
    );
    n.observe_reply(
        "hb",
        &Reply::Session(Box::new(session("s1", "B 主会话", None))),
    );

    n.on_connected("ha", 50);
    assert!(send(&n, "ha", 10, Some("s1"), finish("t1", true, false, None)).is_empty());
    assert_eq!(
        send(&n, "hb", 10, Some("s1"), finish("t1", true, false, None)),
        vec![note("B 主会话", "已完成")]
    );

    let resolved = Event::ApprovalResolved {
        approval_id: "req-1".into(),
        decision: ApprovalDecision::Allow,
        history_source_id: None,
        resolved_by: DecisionActor::Human,
    };
    assert!(send(&n, "ha", 50, Some("s1"), resolved).is_empty());
    assert_eq!(
        send(&n, "hb", 11, Some("s1"), approval("req-1", "s1", "Bash")),
        vec![note("B 主会话", "等待审批：Bash")]
    );

    // ha 建库重置（序号倒退）清空 ha 旧状态，不影响 hb。
    n.on_connected("ha", 0);
    assert_eq!(
        send(&n, "ha", 1, Some("s1"), finish("t1", true, false, None)),
        vec![note("MeshAgent", "已完成")]
    );
    assert!(send(&n, "hb", 12, Some("s1"), finish("t1", true, false, None)).is_empty());

    n.clear_hub("ha");
    assert_eq!(
        send(&n, "hb", 13, Some("s1"), finish("t2", true, false, None)),
        vec![note("B 主会话", "已完成")]
    );
}

#[test]
fn suppresses_parent_done_only_for_active_unarchived_direct_children() {
    let n = MobileNotifier::new();
    let upd = |h, seq, id, p, st, ar| {
        let ev = Event::SessionUpdated {
            session: Box::new(session_with(id, p, st, ar)),
        };
        assert!(send(&n, h, seq, Some(id), ev).is_empty());
    };
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![
                session("p1", "主一", None),
                session("p2", "主二", None),
                session_with("c1", Some("p1"), SessionStatus::Running, false),
                session_with("c2", Some("p2"), SessionStatus::Running, false),
            ],
        },
    );
    n.observe_reply(
        "h2",
        &Reply::Sessions {
            sessions: vec![
                session("p1", "主机二", None),
                session_with("ch", Some("p1"), SessionStatus::WaitingApproval, false),
            ],
        },
    );

    // 直属协作运行中：抑制父成功，但真实失败、审批、提问照旧送达。
    assert!(send(&n, "h1", 1, Some("p1"), finish("t1", true, false, None)).is_empty());
    let fail = finish("t2", false, false, Some("超时"));
    assert_eq!(
        send(&n, "h1", 2, Some("p1"), fail),
        vec![note("主一", "出错：超时")]
    );
    assert_eq!(
        send(&n, "h1", 3, Some("p1"), approval("ap1", "p1", "Bash")),
        vec![note("主一", "等待审批：Bash")]
    );
    assert_eq!(
        send(&n, "h1", 4, Some("p1"), question("q1", "p1", false, false)),
        vec![note("主一", "等待回答")]
    );

    // 等人仍抑制；独立后即使仍在运行也不再抑制，且他父协作互不干扰。
    upd(
        "h1",
        5,
        "c1",
        Some("p1"),
        SessionStatus::WaitingApproval,
        false,
    );
    assert!(send(&n, "h1", 6, Some("p1"), finish("t3", true, false, None)).is_empty());
    upd("h1", 7, "c1", None, SessionStatus::Running, false);
    assert_eq!(
        send(&n, "h1", 8, Some("p1"), finish("t4", true, false, None)),
        vec![note("主一", "已完成")]
    );

    // 归档或结束（Error）后恢复提醒；不同 Hub 严格隔离。
    upd("h1", 9, "c2", Some("p2"), SessionStatus::Running, true);
    assert_eq!(
        send(&n, "h1", 10, Some("p2"), finish("t5", true, false, None)),
        vec![note("主二", "已完成")]
    );
    assert!(send(&n, "h2", 1, Some("p1"), finish("t6", true, false, None)).is_empty());
    upd("h2", 2, "ch", Some("p1"), SessionStatus::Error, false);
    assert_eq!(
        send(&n, "h2", 3, Some("p1"), finish("t7", true, false, None)),
        vec![note("主机二", "已完成")]
    );
}

#[test]
fn suppresses_done_while_queued_and_recovers_after_queue_clears() {
    let n = MobileNotifier::new();
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![session("p1", "主一", None), session("p2", "主二", None)],
        },
    );

    assert!(send(&n, "h1", 1, Some("p1"), queue_ev(&["m1"])).is_empty());
    assert!(send(&n, "h1", 2, Some("p1"), finish("t1", true, false, None)).is_empty());
    // 队列仅抑制本会话成功提醒：真实失败、提问及无关会话不受抑制。
    let fail = finish("t2", false, false, Some("断流"));
    assert_eq!(
        send(&n, "h1", 3, Some("p1"), fail),
        vec![note("主一", "出错：断流")]
    );
    assert_eq!(
        send(&n, "h1", 4, Some("p1"), question("q1", "p1", false, false)),
        vec![note("主一", "等待回答")]
    );
    assert_eq!(
        send(&n, "h1", 5, Some("p2"), finish("t3", true, false, None)),
        vec![note("主二", "已完成")]
    );

    // 清空队列与补齐窗口内的队列变化均同步生效。
    assert!(send(&n, "h1", 6, Some("p1"), queue_ev(&[])).is_empty());
    assert_eq!(
        send(&n, "h1", 7, Some("p1"), finish("t4", true, false, None)),
        vec![note("主一", "已完成")]
    );
    n.on_connected("h1", 9);
    assert!(send(&n, "h1", 8, Some("p1"), queue_ev(&["m2"])).is_empty());
    assert!(send(&n, "h1", 9, Some("p1"), Event::BgTasksChanged).is_empty());
    assert!(send(&n, "h1", 10, Some("p1"), finish("t5", true, false, None)).is_empty());
    assert!(send(&n, "h1", 11, Some("p1"), queue_ev(&[])).is_empty());
    assert_eq!(
        send(&n, "h1", 12, Some("p1"), finish("t6", true, false, None)),
        vec![note("主一", "已完成")]
    );
}
