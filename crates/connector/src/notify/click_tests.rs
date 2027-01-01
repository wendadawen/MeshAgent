use mesh_protocol::{ApprovalDecision, DecisionActor, Event};
use serde_json::json;

use super::tests::{approval, env, finish as make_finish, question as make_question};
use super::{NotificationRelay, NotifyEngine, NotifyTarget, NotifyTargetKind};

fn tgt(
    hub: &str,
    sid: Option<&str>,
    kind: NotifyTargetKind,
    turn: Option<&str>,
    req: Option<&str>,
) -> NotifyTarget {
    NotifyTarget {
        hub_id: hub.into(),
        session_id: sid.map(str::to_owned),
        kind,
        turn_id: turn.map(str::to_owned),
        request_id: req.map(str::to_owned),
    }
}

fn finish(turn_id: &str, ok: bool, detail: Option<&str>) -> Event {
    make_finish(turn_id, ok, false, detail)
}

fn question(id: &str, sid: &str, deferred: bool) -> Event {
    make_question(id, sid, false, deferred)
}

#[test]
fn target_sanitization_unifies_length_whitespace_control_and_kind_rules()
-> Result<(), Box<dyn std::error::Error>> {
    // 统一安全规则：拒绝空串、控制字符（含尾部换行）、中间空白与超长（>256 字节）。
    assert!(
        NotifyTarget::new("   ", Some("s1"), NotifyTargetKind::Done, Some("t1"), None).is_none()
    );
    assert!(
        NotifyTarget::new("h1\n", Some("s1"), NotifyTargetKind::Done, Some("t1"), None).is_none()
    );
    assert!(
        NotifyTarget::new(
            "bad id",
            Some("s1"),
            NotifyTargetKind::Done,
            Some("t1"),
            None
        )
        .is_none()
    );
    let oversized = "a".repeat(257);
    assert!(NotifyTarget::new(&oversized, None, NotifyTargetKind::Done, None, None).is_none());
    assert!(
        NotifyTarget::new(&"a".repeat(256), None, NotifyTargetKind::Done, None, None).is_some()
    );

    // 校验 kind 与 sessionId/turnId/requestId 一致性并剥离脏字段。
    assert_eq!(
        NotifyTarget::new(
            " hub-1 ",
            Some("sess-1"),
            NotifyTargetKind::Done,
            Some("turn-1"),
            Some("req-wrong"),
        ),
        Some(tgt(
            "hub-1",
            Some("sess-1"),
            NotifyTargetKind::Done,
            Some("turn-1"),
            None,
        ))
    );
    assert_eq!(
        NotifyTarget::new(
            "hub-1",
            None,
            NotifyTargetKind::Done,
            Some("turn-orphan"),
            None,
        ),
        Some(tgt("hub-1", None, NotifyTargetKind::Done, None, None))
    );
    assert_eq!(
        NotifyTarget::new(
            "hub-1",
            Some("sess-1"),
            NotifyTargetKind::Approval,
            Some("turn-wrong"),
            Some("req-1"),
        ),
        Some(tgt(
            "hub-1",
            Some("sess-1"),
            NotifyTargetKind::Approval,
            None,
            Some("req-1"),
        ))
    );

    // extra JSON 序列化与反序列化白名单校验（剥离非法 ID 与多余敏感键）。
    let approval = tgt(
        "hub-1",
        Some("sess-2"),
        NotifyTargetKind::Approval,
        None,
        Some("req-9"),
    );
    assert_eq!(
        serde_json::to_value(approval).ok(),
        Some(
            json!({ "hubId": "hub-1", "sessionId": "sess-2", "kind": "approval", "requestId": "req-9" })
        )
    );
    for (k, s) in [
        (NotifyTargetKind::Done, "done"),
        (NotifyTargetKind::Failed, "failed"),
        (NotifyTargetKind::Approval, "approval"),
        (NotifyTargetKind::Question, "question"),
    ] {
        assert_eq!(serde_json::to_value(k)?, json!(s));
    }
    let dirty = json!({
        "hubId": " hub-1 ",
        "sessionId": "sess-1",
        "kind": "question",
        "requestId": "req-3",
        "turnId": "bad id",
        "body": "drop",
        "token": "drop"
    });
    assert_eq!(
        serde_json::from_value::<NotifyTarget>(dirty)
            .ok()
            .and_then(NotifyTarget::sanitize),
        Some(tgt(
            "hub-1",
            Some("sess-1"),
            NotifyTargetKind::Question,
            None,
            Some("req-3"),
        ))
    );
    Ok(())
}

#[test]
fn relay_separates_pending_and_emit_and_recovers_after_emit_failure() {
    let relay = NotificationRelay::default();
    let (t1, t2, t3, t4) = (
        tgt(
            "hub-a",
            Some("s1"),
            NotifyTargetKind::Done,
            Some("t1"),
            None,
        ),
        tgt(
            "hub-a",
            Some("s2"),
            NotifyTargetKind::Failed,
            Some("t2"),
            None,
        ),
        tgt(
            "hub-b",
            Some("s3"),
            NotifyTargetKind::Approval,
            None,
            Some("r3"),
        ),
        tgt(
            "hub-c",
            Some("s4"),
            NotifyTargetKind::Question,
            None,
            Some("q4"),
        ),
    );

    assert_eq!(relay.route(t1, true), None);
    assert_eq!(relay.route(t2.clone(), true), None);
    assert_eq!(relay.take_pending(), Some(t2));
    assert_eq!(relay.take_pending(), None);

    assert_eq!(relay.route(t3.clone(), true), Some(t3.clone()));
    assert_eq!(relay.take_pending(), None);

    // 单次 emit 失败仅暂存，不锁死 ready；后续点击直接送达并清空旧残留。
    relay.stash_failed_emit(t3);
    assert_eq!(relay.route(t4.clone(), true), Some(t4));
    assert_eq!(relay.take_pending(), None);

    let rebuilt = tgt(
        "hub-r",
        Some("sr"),
        NotifyTargetKind::Done,
        Some("tr"),
        None,
    );
    assert_eq!(relay.route(rebuilt.clone(), false), None);
    assert_eq!(relay.take_pending(), Some(rebuilt));

    relay.mark_not_ready();
    let after = tgt("hub-d", None, NotifyTargetKind::Failed, None, None);
    assert_eq!(relay.route(after.clone(), true), None);
    relay.clear_hub("hub-other");
    assert_eq!(relay.take_pending(), Some(after));

    relay.mark_not_ready();
    let removed = tgt(
        "hub-gone",
        Some("sg"),
        NotifyTargetKind::Done,
        Some("tg"),
        None,
    );
    assert_eq!(relay.route(removed, true), None);
    relay.clear_hub("hub-gone");
    assert_eq!(relay.take_pending(), None);
}

#[test]
fn live_notifications_carry_real_ids_lowercase_kind_and_no_sensitive_text() {
    let n = NotifyEngine::new();
    let cases = [
        (
            env(1, Some("s1"), finish("t1", true, None)),
            json!({ "hubId": "h1", "sessionId": "s1", "kind": "done", "turnId": "t1" }),
        ),
        (
            env(
                2,
                Some("s1"),
                finish("t2", false, Some("读取 /private/secret_token 失败")),
            ),
            json!({ "hubId": "h1", "sessionId": "s1", "kind": "failed", "turnId": "t2" }),
        ),
        (
            env(
                3,
                Some("s1"),
                approval("ap1", "s1", "Bash", Some("Bearer sk-secret")),
            ),
            json!({ "hubId": "h1", "sessionId": "s1", "kind": "approval", "requestId": "ap1" }),
        ),
        (
            env(4, Some("s1"), question("q1", "s1", false)),
            json!({ "hubId": "h1", "sessionId": "s1", "kind": "question", "requestId": "q1" }),
        ),
        (
            env(
                5,
                Some("c1"),
                Event::RequestEscalated {
                    request_id: "q2".into(),
                },
            ),
            json!({ "hubId": "h1", "sessionId": "c1", "kind": "question", "requestId": "q2" }),
        ),
    ];
    for (envelope, expected_extra) in cases {
        let (out, _) = n.process_envelope("h1", &envelope);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]
                .target
                .clone()
                .and_then(|v| serde_json::to_value(v).ok()),
            Some(expected_extra)
        );
    }
}

#[test]
fn unknown_session_empty_turn_and_multi_catchup_never_fabricate_ids() {
    let n = NotifyEngine::new();
    let (unknown, _) = n.process_envelope("h1", &env(1, None, finish("t-orphan", true, None)));
    assert_eq!(
        unknown[0].target,
        Some(tgt("h1", None, NotifyTargetKind::Done, None, None))
    );

    let (blank, _) = n.process_envelope("h1", &env(2, Some("s1"), finish("   ", true, None)));
    assert_eq!(
        blank[0].target,
        Some(tgt("h1", Some("s1"), NotifyTargetKind::Done, None, None))
    );

    n.on_connected("h1", 10);
    assert!(
        n.process_envelope("h1", &env(5, Some("s1"), question("q-only", "s1", true)))
            .0
            .is_empty()
    );
    let (single, _) = n.process_envelope("h1", &env(10, Some("s1"), Event::BgTasksChanged));
    assert_eq!(
        single[0].target,
        Some(tgt(
            "h1",
            Some("s1"),
            NotifyTargetKind::Question,
            None,
            Some("q-only")
        ))
    );

    n.on_connected("h2", 20);
    assert!(
        n.process_envelope(
            "h2",
            &env(12, Some("s1"), approval("a1", "s1", "Bash", None))
        )
        .0
        .is_empty()
    );
    assert!(
        n.process_envelope("h2", &env(13, Some("s2"), question("q2", "s2", false)))
            .0
            .is_empty()
    );
    let multi = n.drain_catchups();
    assert_eq!(multi.len(), 1);
    assert_eq!(
        multi[0].target,
        Some(tgt("h2", None, NotifyTargetKind::Approval, None, None))
    );
}

#[test]
fn click_resolution_trusts_only_sent_table_and_degrades_resolved_cross_host_and_cold_kill() {
    let n = NotifyEngine::new();
    assert!(n.take_pending().is_none());

    let (ap, _) = n.process_envelope(
        "h1",
        &env(1, Some("s1"), approval("ap1", "s1", "Bash", None)),
    );
    let Some(ap_target) = ap[0].target.clone() else {
        assert!(ap[0].target.is_some());
        return;
    };
    let ap_id = n.register_sent_target(ap_target).map(|r| r.0);

    // 非 tap 动作一律忽略且不误消费已登记 ID，绝不自动批准或执行。
    assert!(n.resolve_click("dismiss", ap_id, |_| true).is_none());
    assert!(n.resolve_click("approve", ap_id, |_| true).is_none());

    // 审批已解决后点击：去掉 requestId 退化至该会话，且已消费 ID 不可重复注入。
    let resolved = Event::ApprovalResolved {
        approval_id: "ap1".into(),
        decision: ApprovalDecision::Allow,
    };
    assert!(
        n.process_envelope("h1", &env(2, Some("s1"), resolved))
            .0
            .is_empty()
    );
    assert_eq!(
        n.resolve_click("tap", ap_id, |hub| hub == "h1"),
        Some(tgt(
            "h1",
            Some("s1"),
            NotifyTargetKind::Approval,
            None,
            None
        ))
    );
    assert!(n.resolve_click("tap", ap_id, |_| true).is_none());

    // 未知/伪造 ID 或冷杀重启后发送表为空：如实返回 None 退化回首页，不能引导到任意 Hub。
    assert!(n.resolve_click("tap", Some(99_999), |_| true).is_none());
    assert!(n.resolve_click("tap", None, |_| true).is_none());

    // 跨 Hub：仅按发送表真实 hubId 放行已配对 Hub；已移除 Hub 忽略。
    let cross = tgt("h2", Some("s9"), NotifyTargetKind::Done, Some("t9"), None);
    let cross_ok_id = n.register_sent_target(cross.clone()).map(|r| r.0);
    assert_eq!(
        n.resolve_click("tap", cross_ok_id, |hub| hub == "h2"),
        Some(cross.clone())
    );
    let cross_removed_id = n.register_sent_target(cross).map(|r| r.0);
    assert!(
        n.resolve_click("tap", cross_removed_id, |hub| hub == "h1")
            .is_none()
    );
}

#[test]
fn pending_and_live_dispatch_are_mutually_exclusive_and_emit_failure_never_stalls() {
    let n = NotifyEngine::new();

    // 1. 前端未就绪：点击仅写入 pending（不返回实时 emit），多次点击仅保留最新一条。
    let first_id = n
        .register_sent_target(tgt(
            "h1",
            Some("s1"),
            NotifyTargetKind::Done,
            Some("t1"),
            None,
        ))
        .map(|r| r.0);
    let second_id = n
        .register_sent_target(tgt(
            "h1",
            Some("s2"),
            NotifyTargetKind::Question,
            None,
            Some("q9"),
        ))
        .map(|r| r.0);
    assert!(n.resolve_click("tap", first_id, |_| true).is_none());
    assert!(n.resolve_click("tap", second_id, |_| true).is_none());

    // 暂存期间提问被解决，认领时自动剥离 requestId，且消费一次即清空。
    let q_resolved = Event::QuestionResolved {
        question_id: "q9".into(),
        answer: "done".into(),
        resolved_by: DecisionActor::Human,
    };
    assert!(
        n.process_envelope("h1", &env(1, Some("s2"), q_resolved))
            .0
            .is_empty()
    );
    assert_eq!(
        n.take_pending(),
        Some(tgt(
            "h1",
            Some("s2"),
            NotifyTargetKind::Question,
            None,
            None
        ))
    );
    assert!(n.take_pending().is_none());

    // 2. 前端已就绪：点击仅走实时返回，不写入 pending。
    let warm = tgt("h1", Some("s3"), NotifyTargetKind::Done, Some("t3"), None);
    let warm_id = n.register_sent_target(warm.clone()).map(|r| r.0);
    assert_eq!(
        n.resolve_click("tap", warm_id, |_| true),
        Some(warm.clone())
    );
    assert!(n.take_pending().is_none());

    // 3. 实时 emit 失败回存兜底，但不卡住后续实时点击，且后续点击会覆盖旧兜底防止双重消费。
    n.stash_failed_emit(warm);
    let next = tgt("h1", Some("s4"), NotifyTargetKind::Done, Some("t4"), None);
    let next_id = n.register_sent_target(next.clone()).map(|r| r.0);
    assert_eq!(n.resolve_click("tap", next_id, |_| true), Some(next));
    assert!(n.take_pending().is_none());

    // 4. WebView 重载回到未就绪态时，emit 失败回存可在重载后认领；移除 Hub 同步清空映射与暂存。
    let failed = tgt("h2", Some("s1"), NotifyTargetKind::Done, Some("t1"), None);
    n.stash_failed_emit(failed.clone());
    n.mark_not_ready();
    assert_eq!(n.take_pending(), Some(failed.clone()));

    n.mark_not_ready();
    let h2_pending_id = n.register_sent_target(failed.clone()).map(|r| r.0);
    let h2_sent_id = n.register_sent_target(failed).map(|r| r.0);
    assert!(n.resolve_click("tap", h2_pending_id, |_| true).is_none());
    n.clear_hub("h2");
    assert!(n.take_pending().is_none());
    assert!(n.resolve_click("tap", h2_sent_id, |_| true).is_none());
}

#[test]
fn anti_stacking_reuses_same_session_id_caps_total_and_auto_dismisses() {
    let n = NotifyEngine::new();
    assert!(n.take_pending().is_none());

    // 1. 同会话多轮完成/审批一律复用同一通知 ID，避免通知栏堆叠。
    let (s1_id, evicted) = n
        .register_sent_target(tgt(
            "h1",
            Some("s1"),
            NotifyTargetKind::Done,
            Some("t1"),
            None,
        ))
        .unwrap();
    assert!(evicted.is_empty());
    let (s1_ap_id, evicted) = n
        .register_sent_target(tgt(
            "h1",
            Some("s1"),
            NotifyTargetKind::Approval,
            None,
            Some("ap-1"),
        ))
        .unwrap();
    assert_eq!(s1_ap_id, s1_id);
    assert!(evicted.is_empty());

    // 2. 审批解决事件受 seq > last_seen_seq 保护，重复帧不再触发撤回。
    let resolved = env(
        2,
        Some("s1"),
        Event::ApprovalResolved {
            approval_id: "ap-1".into(),
            decision: ApprovalDecision::Allow,
        },
    );
    assert_eq!(n.process_envelope("h1", &resolved).1, vec![s1_id]);
    assert!(n.process_envelope("h1", &resolved).1.is_empty());

    // 3. 超过 5 条展示上限时，优先淘汰最旧的普通完成提醒，保留待处理审批。
    let (ap_keep, _) = n
        .register_sent_target(tgt(
            "h1",
            Some("s-ap"),
            NotifyTargetKind::Approval,
            None,
            Some("ap-keep"),
        ))
        .unwrap();
    let mut done_ids = Vec::new();
    for i in 0..4 {
        let sid = format!("s-done-{i}");
        let (id, ev) = n
            .register_sent_target(tgt(
                "h1",
                Some(&sid),
                NotifyTargetKind::Done,
                Some("t"),
                None,
            ))
            .unwrap();
        assert!(ev.is_empty());
        done_ids.push(id);
    }
    let (_, evicted_on_sixth) = n
        .register_sent_target(tgt(
            "h1",
            Some("s-done-4"),
            NotifyTargetKind::Done,
            Some("t"),
            None,
        ))
        .unwrap();
    assert_eq!(evicted_on_sixth, vec![done_ids[0]]);
    assert_ne!(evicted_on_sixth[0], ap_keep);

    // 5. 回到前台一键清理普通完成/失败提醒，未处理审批保持保留直到查看对应会话。
    let info_dismissed = n.dismiss_informational();
    assert_eq!(info_dismissed.len(), 4);
    assert!(!info_dismissed.contains(&ap_keep));
    assert_eq!(n.dismiss_session("h1", "s-ap").0, vec![ap_keep]);
    assert!(n.dismiss_session("h1", "s-ap").0.is_empty());
}

#[test]
fn cold_tap_only_consumes_confirmed_targets_once() {
    let dir = std::env::temp_dir().join(format!("mesh-tap-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let target = tgt("h", Some("chat"), NotifyTargetKind::Done, Some("t"), None);
    let first = NotifyEngine::in_app_dir(&dir);
    let (id, _) = first.register_sent_target(target.clone()).unwrap();
    first.confirm_display(id);
    drop(first);
    let second = NotifyEngine::in_app_dir(&dir);
    assert!(second.take_pending().is_none());
    assert_eq!(
        second.resolve_click("tap", Some(id), |h| h == "h"),
        Some(target.clone())
    );
    assert!(second.resolve_click("tap", Some(id), |_| true).is_none());
    let (next, _) = second.register_sent_target(target.clone()).unwrap();
    assert_ne!(next, id);
    second.confirm_display(next);
    second.dismiss_session("h", "chat");
    drop(second);
    let third = NotifyEngine::in_app_dir(&dir);
    assert!(third.take_pending().is_none());
    assert!(third.resolve_click("tap", Some(next), |_| true).is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
