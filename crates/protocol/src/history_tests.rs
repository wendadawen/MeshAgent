//! 历史页与单条事件严格使用同一解码契约。

use serde_json::{Value, json};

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
fn session_detail_rejects_unknown_events_and_variants() -> Result<(), serde_json::Error> {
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

    assert!(serde_json::from_value::<Reply>(payload).is_err());
    Ok(())
}

#[test]
fn history_and_collab_reject_unknown_events() {
    for kind in ["session_history_page", "collab_turn_events"] {
        let data = json!({"type":kind,"has_more":true,"events":[
            {"seq":1,"ts":1,"event":{"type":"text_delta","text":"ok"}},
            {"seq":2,"ts":2,"event":{"type":"future_evt"}}
        ]});
        assert!(serde_json::from_value::<Reply>(data).is_err());
    }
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
        let via_page = parse_history_events(&format!("[{raw}]"))?;
        assert_eq!(via_page.len(), 1);
        assert_eq!(via_page[0], direct);
        assert_eq!(
            serde_json::to_vec(&via_page[0])?,
            serde_json::to_vec(&direct)?
        );
    }

    Ok(())
}

#[test]
fn original_and_reordered_keys_match_event_deserialize_for_all_variants()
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
        active_bg_tasks: 0,
        running_commands: 0,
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
                error: None,
                handled_at: None,
                created_at: 1,
                finished_at: None,
            },
        },
        Event::UserMessage {
            text: "hi".into(),
            images: vec![img.clone()],
            send_key: None,
        },
        Event::QueueUpdated {
            queue: vec![QueuedMessage {
                id: "q1".into(),
                text: "later".into(),
                images: vec![img.clone()],
                send_key: None,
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
            send_key: None,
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
        let original = parse_history_events(&format!("[{type_first}]"))?;
        assert_eq!(original, vec![expected.clone()]);
        assert_eq!(
            serde_json::to_vec(&original[0])?,
            serde_json::to_vec(&expected)?
        );

        // 构造将 "type" 移到末尾的乱序事件 JSON，验证乱序与原始顺序输出逐字节一致。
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
        let reordered = parse_history_events(&format!("[{raw_reordered}]"))?;
        assert_eq!(reordered, vec![expected.clone()]);
        assert_eq!(
            serde_json::to_vec(&reordered[0])?,
            serde_json::to_vec(&expected)?
        );
    }

    // 验证原始顺序对 null 缺省字段（images / held / input_summary）与直接反序列化一致。
    for raw in [
        r#"{"seq":1,"ts":1,"session_id":"s1","event":{"type":"user_message","text":"hi","images":null}}"#,
        r#"{"seq":2,"ts":2,"session_id":"s1","event":{"type":"queue_updated","queue":[],"held":null}}"#,
        r#"{"seq":3,"ts":3,"session_id":"s1","event":{"type":"tool_finished","call_id":"c1","ok":true,"output_summary":"ok","input_summary":null}}"#,
        r#"{"seq":4,"ts":4,"session_id":"s1","event":{"type":"user_steered","turn_id":"t1","text":"x","images":null}}"#,
    ] {
        let direct: EventEnvelope = serde_json::from_str(raw)?;
        let via_page = parse_history_events(&format!("[{raw}]"))?;
        assert_eq!(via_page, vec![direct]);
    }
    Ok(())
}

#[test]
fn history_pages_reject_corrupt_envelope_and_bad_known_event() {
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
        // 已知事件字段损坏
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"text_delta","text":123}}]"#,
        r#"[{"seq":1,"ts":1,"session_id":"s1","event":{"type":"tool_finished","call_id":"c","ok":"yes","output_summary":"x"}}]"#,
        // 原始顺序重复 "type"（含字符串与 null）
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
