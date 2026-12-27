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
        },
    )];
    assert_eq!(slots.dismiss_for_events("h1", &fin_evs), vec![q2_id]);
}
