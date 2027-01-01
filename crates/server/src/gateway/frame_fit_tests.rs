//! `frame_fit` 单元回归测试（含 JSON 转义膨胀与 200 条含 ANSI `ToolFinished` 事件降级）。

use super::*;
use mesh_protocol::{EventEnvelope, ImageAttachment};

#[test]
fn degrades_oversized_history_page_instead_of_locking_out() {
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
        },
    };
    let frame = ServerFrame::Response {
        id: 7,
        result: RpcResult::Ok(Box::new(Reply::SessionHistoryPage {
            events: vec![huge],
            has_more: false,
        })),
    };
    let bytes = fit_frame(frame, 1024, true).ok().flatten().unwrap();
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    let ServerFrame::Response {
        result: RpcResult::Ok(reply),
        ..
    } = decoded
    else {
        panic!("oversized history page should degrade instead of failing");
    };
    let Reply::SessionHistoryPage { events, .. } = *reply else {
        panic!("expected SessionHistoryPage");
    };
    let Event::UserMessage { images, .. } = &events[0].event else {
        panic!("expected UserMessage");
    };
    assert!(images[0].data_base64.is_empty());
}

#[test]
fn degrades_oversized_session_detail_queue_images() {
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
                queued_at: 1,
            }],
            queue_held: false,
            pending_approvals: Vec::new(),
            pending_questions: Vec::new(),
            stats: None,
            collab: Vec::new(),
        })),
    };
    let bytes = fit_frame(frame, 1024, true).ok().flatten().unwrap();
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    assert!(matches!(
        decoded,
        ServerFrame::Response {
            result: RpcResult::Ok(reply),
            ..
        } if matches!(reply.as_ref(), Reply::SessionDetail { queue, .. } if queue[0].images[0].data_base64.is_empty())
    ));
}

#[test]
fn degrades_text_thinking_tool_started_collab_turn_events_and_queue_text() {
    let mut s = "a".repeat(16 * 1024 + 10);
    assert!(truncate_with_suffix(
        &mut s,
        16 * 1024,
        DEGRADED_TOOL_SUFFIX
    ));
    assert!(s.len() <= 16 * 1024, "截断后长度不得反向膨胀");

    let mut text_ev = Event::TextDelta {
        text: "x".repeat(20 * 1024),
    };
    assert!(degrade_oversized_event(
        &mut text_ev,
        DEGRADED_TOOL_TEXT_BYTES
    ));
    let mut think_ev = Event::ThinkingDelta {
        text: "y".repeat(20 * 1024),
    };
    assert!(degrade_oversized_event(
        &mut think_ev,
        DEGRADED_TOOL_TEXT_BYTES
    ));
    let mut started_ev = Event::ToolStarted {
        call_id: "c1".into(),
        name: "sh".into(),
        input_summary: "z".repeat(20 * 1024),
    };
    assert!(degrade_oversized_event(
        &mut started_ev,
        DEGRADED_TOOL_TEXT_BYTES
    ));

    let mut collab_reply = Reply::CollabTurnEvents {
        events: vec![EventEnvelope {
            seq: 1,
            ts: 1,
            session_id: Some("c1".into()),
            event: Event::ToolFinished {
                call_id: "c1".into(),
                ok: true,
                output_summary: "o".repeat(20 * 1024),
                input_summary: None,
            },
        }],
        has_more: false,
    };
    assert!(degrade_oversized_reply(
        &mut collab_reply,
        DEGRADED_TOOL_TEXT_BYTES,
        false
    ));
    assert!(matches!(
        collab_reply,
        Reply::CollabTurnEvents { events, .. }
            if matches!(&events[0].event, Event::ToolFinished { output_summary, .. } if output_summary.len() <= DEGRADED_TOOL_TEXT_BYTES)
    ));
}

#[test]
fn json_escaped_len_matches_serde_json_exactly() {
    let mut sample = String::new();
    for b in 0u8..=0x7f {
        sample.push(b as char);
    }
    sample.push_str("中文🚀\u{2028}\u{2029}");
    let encoded = serde_json::to_vec(&sample).unwrap();
    assert_eq!(json_escaped_len(&sample), encoded.len() - 2);
}

#[test]
fn degrades_200_ansi_tool_finished_events_within_32_mib_budget() {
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

    let bytes = fit_frame(frame, FRAME_BUDGET, true).ok().flatten().unwrap();
    assert!(bytes.len() <= FRAME_BUDGET);
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    let ServerFrame::Response {
        result: RpcResult::Ok(reply),
        ..
    } = decoded
    else {
        panic!("200 条含 ANSI ToolFinished 回合必须降级成功而非返回错误");
    };
    let Reply::SessionHistoryPage { events, .. } = *reply else {
        panic!("expected SessionHistoryPage");
    };
    assert_eq!(events.len(), 200, "JSON 预算降级后应保留全部 200 条事件");
    for env in &events {
        if let Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } = &env.event
        {
            assert!(json_escaped_len(output_summary) <= DEGRADED_TOOL_TEXT_BYTES);
            if let Some(inp) = input_summary {
                assert!(json_escaped_len(inp) <= DEGRADED_TOOL_TEXT_BYTES);
            }
        }
    }
}

#[test]
fn halves_excessive_events_preserving_paging_direction_and_sets_has_more() {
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
    let h_bytes = fit_frame(hist, 2048, true).ok().flatten().unwrap();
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
    let c_bytes = fit_frame(collab, 2048, true).ok().flatten().unwrap();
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
