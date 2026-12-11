use serde_json::json;

use super::*;

#[test]
fn parses_claude_streaming_deltas_tools_and_error_results() {
    let mut parser = ClaudeTurnParser::new(None);
    let (init, _) = parser.push(&json!({
        "type": "system",
        "subtype": "init",
        "session_id": "sid-1"
    }));
    assert!(
        matches!(init.as_slice(), [DriverEvent::ExternalId { external_id }] if external_id == "sid-1")
    );

    let (text, _) = parser.push(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "你好" } }
    }));
    assert!(matches!(text.as_slice(), [DriverEvent::TextDelta { text }] if text == "你好"));

    // 流式起手空 input 不得吞掉随后 assistant 块里的完整工具参数
    let (empty_tool, _) = parser.push(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_start", "content_block": { "type": "tool_use", "id": "tu-1", "name": "Bash", "input": {} } }
    }));
    assert!(empty_tool.is_empty());
    let (full_tool, _) = parser.push(&json!({
        "type": "assistant",
        "message": { "content": [{ "type": "tool_use", "id": "tu-1", "name": "Bash", "input": { "command": "ls -la" } }] }
    }));
    assert!(matches!(
        full_tool.as_slice(),
        [DriverEvent::ToolStarted { call_id, name, input_summary }]
            if call_id == "tu-1" && name == "Bash" && input_summary == "ls -la"
    ));

    let (res_events, finish) = parser.push(&json!({
        "type": "result",
        "is_error": true,
        "result": "认证失败",
        "usage": {
            "input_tokens": 10,
            "cache_read_input_tokens": 40,
            "cache_creation_input_tokens": 5,
            "output_tokens": 5
        },
        "modelUsage": { "claude-sonnet": { "contextWindow": 200000 } }
    }));
    assert!(matches!(
        res_events.as_slice(),
        [DriverEvent::ContextWindow { limit: 200000 }]
    ));
    assert_eq!(
        finish,
        Some((
            false,
            Some("认证失败".into()),
            Some(TurnUsage {
                input_tokens: 55,
                output_tokens: 5,
                total_tokens: 60,
                cache_read_tokens: 40,
                cache_creation_tokens: 5,
                cost_usd_micros: None,
                cost_counter_usd_micros: None,
            })
        ))
    );
}

#[test]
fn measures_streamed_request_instead_of_turn_totals_and_keeps_cost_counter() {
    let mut parser = ClaudeTurnParser::new(None);
    let (first, _) = parser.push(&json!({
        "type": "stream_event", "event": {
            "type": "message_start", "message": {
                "model": "claude-sonnet", "usage": {
                    "input_tokens": 10_000, "cache_read_input_tokens": 52_000,
                    "cache_creation_input_tokens": 6_000, "output_tokens": 1
                }
            }
        }
    }));
    assert!(matches!(
        first.as_slice(),
        [DriverEvent::ContextUpdated { used: 68_001, .. }]
    ));
    parser.push(&json!({"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":882}}}));
    let (last, _) = parser.push(&json!({"type":"stream_event","event":{"type":"message_stop"}}));
    assert!(matches!(
        last.as_slice(),
        [DriverEvent::ContextUpdated { used: 68_882, .. }]
    ));
    let (events, finish) = parser.push(&json!({
        "type":"result",
        "usage":{"input_tokens":660_343,"output_tokens":2_703},
        "total_cost_usd":0.635420,
        "modelUsage":{"claude-sonnet":{"contextWindow":1_000_000}, "other":{"contextWindow":2_000_000}}
    }));
    assert!(matches!(
        events.as_slice(),
        [DriverEvent::ContextUpdated {
            used: 68_882,
            limit: Some(1_000_000)
        }]
    ));
    assert!(matches!(finish, Some((true, None, Some(usage)))
        if usage.total_tokens == 663_046 && usage.cost_usd_micros.is_none()
            && usage.cost_counter_usd_micros == Some(635_420)));
}
