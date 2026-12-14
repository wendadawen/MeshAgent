use mesh_protocol::StreamChannel;
use serde_json::json;

use super::*;

fn stream(parser: &mut ClaudeTurnParser, event: Value) -> Vec<DriverEvent> {
    parser
        .push(&json!({"type":"stream_event", "event":event}))
        .0
}

fn assistant(id: &str, content: Value) -> Value {
    json!({"type":"assistant", "message":{"id":id,"content":content}})
}

fn delta(parser: &mut ClaudeTurnParser, text: &str) {
    stream(
        parser,
        json!({"type":"content_block_delta", "delta":{"type":"text_delta", "text":text}}),
    );
}

#[test]
fn thinking_snapshot_does_not_commit_abandoned_text() {
    for ending in ["api_retry", "abandoned", "late_retry"] {
        let mut parser = ClaudeTurnParser::new(None);
        stream(
            &mut parser,
            json!({"type":"message_start", "message":{"id":"a"}}),
        );
        stream(
            &mut parser,
            json!({"type":"content_block_delta", "delta":{"type":"thinking_delta", "thinking":"推理"}}),
        );
        let thought = assistant("a", json!([{"type":"thinking", "thinking":"推理"}]));
        parser.push(&thought);
        delta(&mut parser, "草稿🚀");
        // 晚到的思考块副本也不能确认正文。
        parser.push(&thought);
        if ending == "late_retry" {
            stream(&mut parser, json!({"type":"message_stop"}));
        }
        let retry = json!({"type":"system", "subtype":"api_retry"});
        let events = if ending == "abandoned" {
            stream(
                &mut parser,
                json!({"type":"message_stop", "abandoned_blocks":[1]}),
            )
        } else {
            parser.push(&retry).0
        };
        assert!(matches!(
            events.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 3
            }]
        ));
        assert!(parser.push(&retry).0.is_empty());
        let fallback = assistant("a", json!([{"type":"text", "text":"重试正文"}]));
        assert!(
            matches!(parser.push(&fallback).0.as_slice(), [DriverEvent::TextDelta{text}] if text == "重试正文")
        );
    }
}

#[test]
fn snapshot_only_advances_matching_unicode_prefix() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"a"}}),
    );
    delta(&mut parser, "确认🚀尾部");
    let snapshot = assistant("a", json!([{"type":"text", "text":"确认🚀"}]));
    assert!(parser.push(&snapshot).0.is_empty());
    assert!(parser.push(&snapshot).0.is_empty());
    let events = parser
        .push(&json!({"type":"system", "subtype":"api_retry"}))
        .0;
    assert!(matches!(
        events.as_slice(),
        [DriverEvent::StreamRollback {
            channel: StreamChannel::Text,
            chars: 2
        }]
    ));
}

#[test]
fn non_streamed_answer_after_tool_is_deduplicated_by_message_id() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"a"}}),
    );
    delta(&mut parser, "先查");
    let first = assistant(
        "a",
        json!([{"type":"text", "text":"先查"},{"type":"tool_use","id":"tool"}]),
    );
    assert!(matches!(
        parser.push(&first).0.as_slice(),
        [DriverEvent::ToolStarted { .. }]
    ));
    stream(&mut parser, json!({"type":"message_stop"}));
    parser.push(&json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"tool"}]}}));
    let second = assistant("b", json!([{"type":"text", "text":"结论"}]));
    assert!(
        matches!(parser.push(&second).0.as_slice(), [DriverEvent::TextDelta{text}] if text == "结论")
    );
    for msg in [&first, &second] {
        assert!(parser.push(msg).0.is_empty());
    }
    assert!(
        parser
            .push(&json!({"type":"result", "result":"结论"}))
            .0
            .is_empty()
    );
}

#[test]
fn new_message_id_without_stream_start_does_not_inherit_previous_deltas() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"a"}}),
    );
    delta(&mut parser, "第一条");
    stream(&mut parser, json!({"type":"message_stop"}));
    let second = assistant("b", json!([{"type":"text", "text":"第二条"}]));
    assert!(
        matches!(parser.push(&second).0.as_slice(), [DriverEvent::TextDelta{text}] if text == "第二条")
    );
    assert!(parser.push(&second).0.is_empty());
}

#[test]
fn stale_snapshot_after_tool_cannot_suppress_result_only_answer() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"a"}}),
    );
    delta(&mut parser, "工具前");
    let first = assistant("a", json!([{"type":"text","text":"工具前"}]));
    parser.push(&first);
    stream(&mut parser, json!({"type":"message_stop"}));
    parser.push(&json!({"type":"user", "message":{"content":[{"type":"tool_result","tool_use_id":"tool"}]}}));
    assert!(parser.push(&first).0.is_empty());
    let (events, finish) = parser.push(&json!({"type":"result","result":"工具后"}));
    assert!(matches!(events.as_slice(), [DriverEvent::TextDelta{text}] if text == "工具后"));
    assert!(matches!(finish, Some((true, None, _))));
}
