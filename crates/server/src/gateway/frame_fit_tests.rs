//! `frame_fit` 单元回归测试（含 JSON 转义膨胀与 200 条含 ANSI `ToolFinished` 事件连续分页）。

use super::*;
use mesh_protocol::{Event, EventEnvelope, ImageAttachment};

#[test]
fn single_item_over_frame_limit_reports_error() {
    let huge = EventEnvelope {
        seq: 1,
        ts: 1,
        session_id: Some("s1".into()),
        event: Event::UserMessage {
            text: "hi".into(),
            images: vec![ImageAttachment {
                name: "big.png".into(),
                mime_type: "image/png".into(),
                data_base64: "A".repeat(4096),
            }],
            send_key: None,
        },
    };
    let frame = ServerFrame::Response {
        id: 7,
        result: RpcResult::Ok(Box::new(Reply::SessionHistoryPage {
            events: vec![huge],
            has_more: false,
        })),
    };
    let bytes = fit_frame(frame, 1024).ok().flatten().unwrap();
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    assert!(matches!(
        decoded,
        ServerFrame::Response {
            result: RpcResult::Err(_),
            ..
        }
    ));
}

#[test]
fn oversized_queue_images_are_never_silently_cleared() {
    use mesh_protocol::{PermissionMode, ProviderKind, QueuedMessage, Session, SessionStatus};
    let img = ImageAttachment {
        name: "q.png".into(),
        mime_type: "image/png".into(),
        data_base64: "B".repeat(4096),
    };
    let frame = ServerFrame::Response {
        id: 8,
        result: RpcResult::Ok(Box::new(Reply::SessionDetail {
            session: Box::new(Session {
                id: "s1".into(),
                title: "t".into(),
                provider: ProviderKind::Mock,
                model: "m".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                agent_models: std::collections::BTreeMap::new(),
                cwd: None,
                permission: PermissionMode::Ask,
                status: SessionStatus::Idle,
                external_id: None,
                parent_id: None,
                archived: false,
                unread: false,
                pinned_at: None,
                context_used: None,
                context_limit: 0,
                auto_compact_threshold: None,
                process_alive: false,
                active_bg_tasks: 0,
                running_commands: 0,
                pending_summary: None,
                created_at: 1,
                updated_at: 1,
                last_user_message_at: 1,
            }),
            events: Vec::new(),
            has_more: false,
            queue: vec![QueuedMessage {
                id: "q1".into(),
                text: "hi".into(),
                images: vec![img],
                send_key: None,
            }],
            queue_held: false,
            pending_approvals: Vec::new(),
            pending_questions: Vec::new(),
            stats: None,
            collab: Vec::new(),
        })),
    };
    let bytes = fit_frame(frame, 1024).ok().flatten().unwrap();
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    assert!(matches!(
        decoded,
        ServerFrame::Response {
            result: RpcResult::Err(_),
            ..
        }
    ));
}

#[test]
fn oversized_body_events_require_resync_without_truncation() {
    for event in [
        Event::TextDelta {
            text: "x".repeat(20000),
        },
        Event::ThinkingDelta {
            text: "y".repeat(20000),
        },
        Event::ToolStarted {
            call_id: "c".into(),
            name: "sh".into(),
            input_summary: "z".repeat(20000),
        },
    ] {
        let frame = ServerFrame::Event {
            envelope: EventEnvelope {
                seq: 5,
                ts: 1,
                session_id: None,
                event,
            },
        };
        let raw = fit_frame(frame, 18000).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<ServerFrame>(&raw).unwrap(),
            ServerFrame::StreamResync { latest_seq: 5 }
        );
    }
}

#[test]
fn json_escaped_len_matches_serde_json_exactly() {
    let mut sample = String::new();
    for b in 0u8..=0x7f {
        sample.push(b as char);
    }
    sample.push_str("中文🚀\u{2028}\u{2029}");
    let encoded = serde_json::to_vec(&sample).unwrap();
    assert_eq!(crate::util::json_serialized_len(&sample), encoded.len());
}

#[test]
fn pages_200_ansi_tool_finished_events_within_32_mib_budget() {
    // 每条含 16 KiB 原始 ANSI `\x1b`，JSON 转义膨胀 6 倍（单字段约 96 KiB，双字段 200 条约 38.4 MiB）。
    let ansi_16k = "\x1b".repeat(16 * 1024);
    let events: Vec<EventEnvelope> = (1..=200u64)
        .map(|seq| EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: Some("s-ansi".into()),
            event: Event::ToolFinished {
                call_id: format!("c-{seq}"),
                ok: true,
                output_summary: ansi_16k.clone(),
                input_summary: Some(ansi_16k.clone()),
            },
        })
        .collect();
    let frame = ServerFrame::Response {
        id: 99,
        result: RpcResult::Ok(Box::new(Reply::SessionHistoryPage {
            events,
            has_more: false,
        })),
    };
    assert!(crate::util::json_serialized_len(&frame) > FRAME_BUDGET);

    let bytes = fit_frame(frame, FRAME_BUDGET).ok().flatten().unwrap();
    assert!(bytes.len() <= FRAME_BUDGET);
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    let ServerFrame::Response {
        result: RpcResult::Ok(reply),
        ..
    } = decoded
    else {
        panic!("200 条含 ANSI ToolFinished 回合必须降级成功而非返回错误");
    };
    let Reply::SessionHistoryPage { events, has_more } = *reply else {
        panic!("必须返回历史页");
    };
    assert!(has_more && !events.is_empty() && events.len() < 200);
    for (index, env) in events.iter().rev().enumerate() {
        assert_eq!(env.seq, 200 - index as u64);
        let Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } = &env.event
        else {
            panic!("事件类型错误")
        };
        assert_eq!(output_summary, &ansi_16k);
        assert_eq!(input_summary.as_ref(), Some(&ansi_16k));
    }
}

#[test]
fn pages_excessive_events_preserving_paging_direction_and_sets_has_more() {
    let mk_events = |count: u64| -> Vec<EventEnvelope> {
        (1..=count)
            .map(|seq| EventEnvelope {
                seq,
                ts: seq as i64,
                session_id: Some("s1".into()),
                event: Event::TextDelta {
                    text: format!("msg-{seq}-{}", "a".repeat(256)),
                },
            })
            .collect()
    };
    // SessionHistoryPage 保留尾部（贴近 before_seq）并置 has_more=true。
    let hist = ServerFrame::Response {
        id: 1,
        result: RpcResult::Ok(Box::new(Reply::SessionHistoryPage {
            events: mk_events(40),
            has_more: false,
        })),
    };
    let h_bytes = fit_frame(hist, 2048).ok().flatten().unwrap();
    let ServerFrame::Response {
        result: RpcResult::Ok(h_reply),
        ..
    } = serde_json::from_slice(&h_bytes).unwrap()
    else {
        panic!("history page should trim instead of erroring");
    };
    let Reply::SessionHistoryPage { events, has_more } = *h_reply else {
        panic!("expected SessionHistoryPage");
    };
    assert!(has_more);
    assert!(events.len() < 40 && !events.is_empty());
    assert_eq!(events.last().map(|e| e.seq), Some(40));

    // CollabTurnEvents 保留头部（贴近 after_seq）并置 has_more=true。
    let collab = ServerFrame::Response {
        id: 2,
        result: RpcResult::Ok(Box::new(Reply::CollabTurnEvents {
            events: mk_events(40),
            has_more: false,
        })),
    };
    let c_bytes = fit_frame(collab, 2048).ok().flatten().unwrap();
    let ServerFrame::Response {
        result: RpcResult::Ok(c_reply),
        ..
    } = serde_json::from_slice(&c_bytes).unwrap()
    else {
        panic!("collab turn events should trim instead of erroring");
    };
    let Reply::CollabTurnEvents { events, has_more } = *c_reply else {
        panic!("expected CollabTurnEvents");
    };
    assert!(has_more);
    assert!(events.len() < 40 && !events.is_empty());
    assert_eq!(events.first().map(|e| e.seq), Some(1));
}
