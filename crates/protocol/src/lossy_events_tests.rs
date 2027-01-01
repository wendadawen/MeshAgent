//! `lossy_events` 回归测试：覆盖快速直出路径、乱序/未知/枚举变体跳过、`session_id: null` 与省略兼容以及损坏字段严格拒绝。

use serde_json::{Value, json};

use super::is_serde_unknown_variant_err;
use crate::{
    ApprovalDecision, ApprovalRequest, CollabTurn, CollabTurnStatus, ContextResetKind,
    DecisionActor, ErrorCode, ErrorPayload, Event, EventEnvelope, HubScope, ImageAttachment,
    PermissionMode, ProviderKind, QuestionItem, QuestionOption, QuestionRequest, QueuedMessage,
    Reply, Session, SessionStatus, StreamChannel, TurnKind, TurnUsage,
};

fn parse_history_events(raw_events: &str) -> Result<Vec<EventEnvelope>, serde_json::Error> {
    let raw =
        format!(r#"{{"type":"session_history_page","has_more":false,"events":{raw_events}}}"#);
    let reply: Reply = serde_json::from_str(&raw)?;
    let Reply::SessionHistoryPage { events, .. } = reply else {
        panic!("预期 SessionHistoryPage");
    };
    Ok(events)
}

#[test]
fn session_detail_skips_unknown_future_events_and_variants() -> Result<(), serde_json::Error> {
    let payload = json!({
        "type": "session_detail",
        "session": {
            "id": "s1",
            "title": "Demo",
            "provider": "mock",
            "model": "mock-1",
            "permission": "auto",
            "status": "idle",
            "external_id": null,
            "parent_id": null,
            "archived": false,
            "context_used": null,
            "created_at": 1,
            "updated_at": 2
        },
        "events": [
            {
                "seq": 1,
                "ts": 100,
                "session_id": "s1",
                "event": { "type": "text_delta", "text": "before" }
            },
            {
                "seq": 2,
                "ts": 101,
                "session_id": "s1",
                "event": { "type": "brand_new_future_event", "payload": { "x": [1, 2, 3] } }
            },
            {
                "seq": 3,
                "ts": 102,
                "session_id": "s1",
                "event": { "type": "hub_invalidated", "scope": "future_scope" }
            },
            {
                "seq": 4,
                "ts": 103,
                "session_id": "s1",
                "event": { "type": "text_delta", "text": "after" }
            }
        ],
        "queue": [],
        "pending_approvals": []
    });

    let reply: Reply = serde_json::from_value(payload)?;
    let Reply::SessionDetail { events, .. } = reply else {
        panic!("预期 SessionDetail");
    };
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0],
        EventEnvelope {
            seq: 1,
            ts: 100,
            session_id: Some("s1".into()),
            event: Event::TextDelta {
                text: "before".into()
            }
        }
    );
    assert_eq!(events[1].seq, 4);
    Ok(())
}

#[test]
fn history_page_and_collab_turn_events_skip_unknown_event() -> Result<(), serde_json::Error> {
    let page: Reply = serde_json::from_value(json!({
        "type": "session_history_page",
        "has_more": true,
        "events": [
            { "seq": 10, "ts": 1, "session_id": "s1", "event": { "type": "future_evt" } },
            { "seq": 11, "ts": 2, "session_id": "s1", "event": { "type": "bg_tasks_changed" } }
        ]
    }))?;
    let Reply::SessionHistoryPage { events, has_more } = page else {
        panic!("预期 SessionHistoryPage");
    };
    assert!(has_more);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 11);

    // 验证 "type" 作为首键的真实线上 JSON 顺序同样支持零分配跳过。
    let events = parse_history_events(
        r#"[
            {"seq": 12, "ts": 1, "session_id": "s1", "event": {"type": "future_evt", "blob": [1,2,3]}},
            {"seq": 13, "ts": 2, "session_id": "s1", "event": {"type": "text_delta", "text": "ok"}}
        ]"#,
    )?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seq, 13);

    // 验证 "type" 非首键的乱序未知事件同样跳过。
    let reordered = parse_history_events(
        r#"[
            {"seq": 14, "ts": 1, "session_id": "s1", "event": {"blob": [1,2,3], "type": "future_evt"}},
            {"seq": 15, "ts": 2, "session_id": "s1", "event": {"text": "ok", "type": "text_delta"}}
        ]"#,
    )?;
    assert_eq!(reordered.len(), 1);
    assert_eq!(reordered[0].seq, 15);

    let collab: Reply = serde_json::from_value(json!({
        "type": "collab_turn_events",
        "events": [
            { "seq": 20, "ts": 1, "session_id": "c1", "event": { "type": "future_evt_2" } }
        ]
    }))?;
    let Reply::CollabTurnEvents { events, has_more } = collab else {
        panic!("预期 CollabTurnEvents");
    };
    assert!(!has_more);
    assert!(events.is_empty());
    Ok(())
}

#[test]
fn session_id_null_and_omitted_match_event_envelope_deserialize() -> Result<(), serde_json::Error> {
    let cases = [
        r#"{"seq":1,"ts":10,"session_id":null,"event":{"type":"text_delta","text":"a"}}"#,
        r#"{"seq":2,"ts":20,"event":{"type":"text_delta","text":"b"}}"#,
        r#"{"seq":3,"ts":30,"session_id":"s1","future_extra":{"k":1},"event":{"type":"bg_tasks_changed","extra":true}}"#,
    ];
    for raw in cases {
        let direct: EventEnvelope = serde_json::from_str(raw)?;
        let via_lossy = parse_history_events(&format!("[{raw}]"))?;
        assert_eq!(via_lossy.len(), 1);
        assert_eq!(via_lossy[0], direct);
        assert_eq!(
            serde_json::to_vec(&via_lossy[0])?,
            serde_json::to_vec(&direct)?
        );
    }

    // 省略 session_id 的未知事件也应正常跳过而非报错。
    let skipped = parse_history_events(
        r#"[{"seq":4,"ts":40,"event":{"type":"future_evt"}},{"seq":5,"ts":50,"session_id":null,"event":{"type":"future_evt_2"}}]"#,
    )?;
    assert!(skipped.is_empty());
    Ok(())
}

#[test]
fn fast_path_and_reordered_keys_match_event_deserialize_for_all_variants()
-> Result<(), serde_json::Error> {
    let img = ImageAttachment {
        name: "a.png".into(),
        mime_type: "image/png".into(),
        data_base64: "AAAA".into(),
    };
    let session = Session {
        id: "s1".into(),
        title: "Demo".into(),
        provider: ProviderKind::Mock,
        model: "mock-1".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: std::collections::BTreeMap::new(),
        permission: PermissionMode::Auto,
        cwd: Some("/tmp".into()),
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: Some(128),
        context_limit: 4096,
        auto_compact_threshold: None,
        process_alive: false,
        pending_summary: None,
        created_at: 1,
        updated_at: 2,
        last_user_message_at: 2,
    };
    let all_events = vec![
        Event::HubInvalidated {
            scope: HubScope::Settings,
        },
        Event::SessionUpdated {
            session: Box::new(session),
        },
        Event::CollabTurnUpdated {
            turn: CollabTurn {
                turn_id: "t1".into(),
                parent_id: "p1".into(),
                child_id: "c1".into(),
                round: 1,
                status: CollabTurnStatus::Running,
                start_seq: Some(1),
                end_seq: None,
                summary: None,
                error: None,
                handled_at: None,
                created_at: 1,
                finished_at: None,
            },
        },
        Event::UserMessage {
            text: "hi".into(),
            images: vec![img.clone()],
        },
        Event::QueueUpdated {
            queue: vec![QueuedMessage {
                id: "q1".into(),
                text: "later".into(),
                images: vec![img.clone()],
                queued_at: 99,
            }],
            held: true,
        },
        Event::TurnStarted {
            turn_id: "turn-1".into(),
            kind: TurnKind::Compact,
        },
        Event::TextDelta {
            text: "hello".into(),
        },
        Event::ThinkingDelta { text: "hmm".into() },
        Event::StreamRollback {
            channel: StreamChannel::Thinking,
            chars: 7,
        },
        Event::ToolStarted {
            call_id: "call-1".into(),
            name: "read".into(),
            input_summary: "a.rs".into(),
        },
        Event::ToolFinished {
            call_id: "call-1".into(),
            ok: true,
            output_summary: "done".into(),
            input_summary: Some("a.rs".into()),
        },
        Event::ApprovalRequested {
            request: ApprovalRequest {
                id: "ap-1".into(),
                session_id: "s1".into(),
                tool_name: "bash".into(),
                summary: "ls".into(),
                detail: Some("ls -la".into()),
                created_at: 5,
            },
        },
        Event::ApprovalResolved {
            approval_id: "ap-1".into(),
            decision: ApprovalDecision::Allow,
        },
        Event::QuestionRequested {
            request: QuestionRequest {
                id: "qu-1".into(),
                session_id: "s1".into(),
                items: vec![QuestionItem {
                    id: "i1".into(),
                    prompt: "pick".into(),
                    options: vec![QuestionOption {
                        description: None,
                        id: "o1".into(),
                        label: "yes".into(),
                    }],
                    multi_select: false,
                    required: false,
                    allow_text: true,
                }],
                deferred: false,
                awaiting_parent: false,
                created_at: 6,
            },
        },
        Event::TurnRetried {
            turn_id: "turn-1".into(),
        },
        Event::AnswerPending {
            question_id: "qu-1".into(),
            pending: true,
        },
        Event::QuestionResolved {
            question_id: "qu-1".into(),
            answer: "yes".into(),
            resolved_by: DecisionActor::Human,
        },
        Event::RequestEscalated {
            request_id: "qu-1".into(),
        },
        Event::AgentSwitched {
            to_provider: ProviderKind::Mock,
            to_model: "mock-2".into(),
            resumed: Some(true),
        },
        Event::ContextUpdated {
            used: 100,
            limit: 1000,
            measured: Some(true),
            reset: Some(ContextResetKind::Compact),
        },
        Event::TurnFinished {
            turn_id: "turn-1".into(),
            ok: false,
            interrupted: false,
            error: Some(ErrorPayload::new(ErrorCode::TurnFailed, "boom")),
            duration_ms: 50,
            wait_ms: 10,
            model: Some("mock-1".into()),
            provider: Some(ProviderKind::Mock),
            usage: Some(TurnUsage::default()),
            suppress_notify: true,
            git_base_sha: Some("aaa".into()),
            git_head_sha: Some("bbb".into()),
        },
        Event::BgTasksChanged,
        Event::UserSteered {
            turn_id: "turn-1".into(),
            text: "steer".into(),
            images: vec![img],
        },
    ];

    for (idx, event) in all_events.into_iter().enumerate() {
        let seq = (idx + 1) as u64;
        let expected = EventEnvelope {
            seq,
            ts: 1_700_000_000 + idx as i64,
            session_id: (idx % 2 == 0).then(|| "s1".to_owned()),
            event,
        };
        let type_first = serde_json::to_string(&expected)?;
        let from_fast = parse_history_events(&format!("[{type_first}]"))?;
        assert_eq!(from_fast, vec![expected.clone()]);
        assert_eq!(
            serde_json::to_vec(&from_fast[0])?,
            serde_json::to_vec(&expected)?
        );

        // 构造将 "type" 移到末尾的乱序事件 JSON，验证慢路径与快速路径输出逐字节一致。
        let mut val: Value = serde_json::from_str(&type_first)?;
        let obj = val["event"].as_object_mut().expect("event object");
        let ty = obj.remove("type").expect("type field");
        let mut reordered_pairs = Vec::new();
        for (k, v) in obj.iter() {
            reordered_pairs.push(format!(
                "{}:{}",
                serde_json::to_string(k)?,
                serde_json::to_string(v)?
            ));
        }
        reordered_pairs.push(format!("\"type\":{}", serde_json::to_string(&ty)?));
        let raw_reordered = format!(
            r#"{{"seq":{seq},"ts":{},"session_id":{},"event":{{{}}}}}"#,
            expected.ts,
            serde_json::to_string(&expected.session_id)?,
            reordered_pairs.join(",")
        );
        let from_slow = parse_history_events(&format!("[{raw_reordered}]"))?;
        assert_eq!(from_slow, vec![expected.clone()]);
        assert_eq!(
            serde_json::to_vec(&from_slow[0])?,
            serde_json::to_vec(&expected)?
        );
    }

    // 验证快速路径对 null 缺省字段（images / held / input_summary）与直接反序列化一致。
    for raw in [
        r#"{"seq":1,"ts":1,"session_id":"s1","event":{"type":"user_message","text":"hi","images":null}}"#,
        r#"{"seq":2,"ts":2,"session_id":"s1","event":{"type":"queue_updated","queue":[],"held":null}}"#,
        r#"{"seq":3,"ts":3,"session_id":"s1","event":{"type":"tool_finished","call_id":"c1","ok":true,"output_summary":"ok","input_summary":null}}"#,
        r#"{"seq":4,"ts":4,"session_id":"s1","event":{"type":"user_steered","turn_id":"t1","text":"x","images":null}}"#,
    ] {
        let direct: EventEnvelope = serde_json::from_str(raw)?;
        let via_lossy = parse_history_events(&format!("[{raw}]"))?;
        assert_eq!(via_lossy, vec![direct]);
    }
    Ok(())
}

#[test]
fn lossy_events_still_reject_corrupt_envelope_and_bad_known_event() {
    for raw in [
        // seq 非法
        r#"[{"seq":"oops","ts":1,"session_id":"s1","event":{"type":"future_evt"}}]"#,
        // 缺失必需信封字段
        r#"[{"ts":1,"session_id":"s1","event":{"type":"text_delta","text":"a"}}]"#,
        r#"[{"seq":1,"session_id":"s1","event":{"type":"text_delta","text":"a"}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1"}]"#,
        // session_id 类型非法或重复
        r#"[{"seq":1,"ts":1,"session_id":123,"event":{"type":"text_delta","text":"a"}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":null,"session_id":null,"event":{"type":"text_delta","text":"a"}}]"#,
        // 已知快速事件字段损坏
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"text_delta","text":123}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"tool_finished","call_id":"c","ok":"yes","output_summary":"x"}}]"#,
        // 快速路径重复 "type"（含字符串与 null）
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"text_delta","text":"ok","type":"text_delta"}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"text_delta","text":"ok","type":null}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"bg_tasks_changed","type":"text_delta"}}]"#,
        // 含枚举事件字段类型错误（非 unknown variant）
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"hub_invalidated","scope":42}}]"#,
        // 非字符串/空字符串/缺失 type
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":999}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":""}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{}}]"#,
        // 首键为未知 type 时仍须检查后续字段，拒绝重复 "type" 键绕过
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"future_evt","x":1,"type":"text_delta"}}]"#,
    ] {
        assert!(
            parse_history_events(raw).is_err(),
            "必须拒绝损坏输入: {raw}"
        );
    }
}

#[test]
fn unknown_variant_matcher_is_strict() {
    assert!(is_serde_unknown_variant_err(
        "unknown variant `future_scope`, expected one of `links`, `settings`"
    ));
    assert!(is_serde_unknown_variant_err(
        "unknown variant `x`, there are no variants"
    ));
    assert!(!is_serde_unknown_variant_err(
        "invalid field containing text unknown variant"
    ));
    assert!(!is_serde_unknown_variant_err(
        "unknown variant `unterminated"
    ));
    assert!(!is_serde_unknown_variant_err(
        "unknown variant `x`, custom message"
    ));
}
