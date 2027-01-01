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
fn revised_tail_keeps_confirmed_unicode_prefix_once() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start","message":{"id":"a"}}),
    );
    delta(&mut parser, "确认🚀草稿");
    let snapshot = |text| assistant("a", json!([{"type":"text","index":0,"text":text}]));
    assert!(parser.push(&snapshot("确认🚀")).0.is_empty());
    let events = parser.push(&snapshot("确认🚀终稿")).0;
    assert!(
        matches!(events.as_slice(),[DriverEvent::StreamRollback{channel:StreamChannel::Text,chars:2},DriverEvent::TextDelta{text}] if text=="终稿")
    );
    assert!(parser.push(&snapshot("确认🚀终稿")).0.is_empty());
    assert!(parser.push(&snapshot("冲突")).0.is_empty());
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

#[test]
fn multi_block_same_message_id_preserves_distinct_blocks_and_deduplicates_snapshot() {
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-multi", "model":"claude-sonnet-4-6"}}),
    );
    stream(
        &mut parser,
        json!({"type":"content_block_start", "index": 0, "content_block":{"type":"text","text":""}}),
    );
    assert!(matches!(
        stream(
            &mut parser,
            json!({"type":"content_block_delta", "index": 0, "delta":{"type":"text_delta","text":"Hello"}}),
        )
        .as_slice(),
        [DriverEvent::TextDelta { text }] if text == "Hello"
    ));
    stream(
        &mut parser,
        json!({"type":"content_block_start", "index": 2, "content_block":{"type":"text","text":""}}),
    );
    assert!(matches!(
        stream(
            &mut parser,
            json!({"type":"content_block_delta", "index": 2, "delta":{"type":"text_delta","text":"Hello world"}}),
        )
        .as_slice(),
        [DriverEvent::TextDelta { text }] if text == "Hello world"
    ));

    // assistant 完整快照包含同 message.id 下的两个文本块，不得因第 2 块与第 1 块共享前缀而重复或丢字。
    let snap = json!({
        "type": "assistant",
        "message": {
            "id": "m-multi",
            "model": "claude-sonnet-4-6",
            "usage": { "input_tokens": 500, "output_tokens": 20 },
            "content": [
                { "type": "text", "text": "Hello" },
                { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "a.rs" } },
                { "type": "text", "text": "Hello world" }
            ]
        }
    });
    let (ev_snap, _) = parser.push(&snap);
    assert!(
        !ev_snap
            .iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { .. })),
        "已通过流式完整下发的多文本块不得在快照中重复吐字: {ev_snap:?}"
    );
}

#[test]
fn stale_assistant_does_not_regress_context_and_new_message_start_rolls_back_unconfirmed_draft() {
    use mesh_protocol::StreamChannel;

    let mut parser = ClaudeTurnParser::new(None);
    // 1) 无 api_retry 直接开启新 message_start 时，残留的未确认草稿必须发射 StreamRollback。
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-abandoned"}}),
    );
    delta(&mut parser, "半截废稿");
    stream(&mut parser, json!({"type":"message_stop"}));

    let next_start = stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-fresh", "usage":{"input_tokens": 2000}}}),
    );
    assert!(
        matches!(
            next_start.as_slice(),
            [
                DriverEvent::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 4
                },
                DriverEvent::ContextUpdated { used: 2000, .. }
            ]
        ),
        "残留未确认草稿在新 message_start 时必须先回滚再发新消息上下文: {next_start:?}"
    );
    delta(&mut parser, "正式回复");
    stream(
        &mut parser,
        json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"}, "usage":{"output_tokens": 50}}),
    );
    let stop_ev = stream(&mut parser, json!({"type":"message_stop"}));
    assert!(matches!(
        stop_ev.as_slice(),
        [DriverEvent::ContextUpdated { used: 2050, .. }]
    ));

    // 2) 迟到的旧消息 (!current) 或同消息较小用量快照绝不能倒退污染 ContextUpdated。
    let (late_old, _) = parser.push(&json!({
        "type": "assistant",
        "message": {
            "id": "m-abandoned",
            "model": "claude-haiku-4-5",
            "usage": { "input_tokens": 100, "output_tokens": 5 },
            "content": []
        }
    }));
    assert!(
        late_old.is_empty(),
        "旧消息迟到快照不得倒退上下文: {late_old:?}"
    );

    let (regressed_same, _) = parser.push(&json!({
        "type": "assistant",
        "message": {
            "id": "m-fresh",
            "usage": { "input_tokens": 2000, "output_tokens": 10 },
            "content": [{ "type": "text", "text": "正式回复" }]
        }
    }));
    assert!(
        regressed_same.is_empty(),
        "同消息较小用量快照不得使上下文倒退: {regressed_same:?}"
    );
}

#[test]
fn lifo_rollback_tool_sealing_repeated_prefix_synthetic_and_multi_step_result_dedup() {
    // 1) 正文在前、思考在后与思考在前、正文在后 -> api_retry 严格按 LIFO 倒序回滚。
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m1"}}),
    );
    delta(&mut parser, "先正文");
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "delta":{"type":"thinking_delta", "thinking":"后思考🚀"}}),
    );
    let rb = parser
        .push(&json!({"type":"system", "subtype":"api_retry"}))
        .0;
    assert!(matches!(
        rb.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 3
            }
        ]
    ));
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m1b"}}),
    );
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "delta":{"type":"thinking_delta", "thinking":"废思考"}}),
    );
    delta(&mut parser, "废正文🚀");
    let rb2 = parser
        .push(&json!({"type":"system", "subtype":"api_retry"}))
        .0;
    assert!(matches!(
        rb2.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 3
            }
        ]
    ));

    // 2) emit_tool_started 必须封口前置草稿，后续 api_retry 不得跨工具回滚正文。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m2"}}),
    );
    delta(&mut parser, "执行前");
    let tool = stream(
        &mut parser,
        json!({"type":"content_block_start", "content_block":{"type":"tool_use", "id":"t1", "name":"Bash", "input":{"command":"ls"}}}),
    );
    assert!(matches!(tool.as_slice(), [DriverEvent::ToolStarted { .. }]));
    assert!(
        parser
            .push(&json!({"type":"system", "subtype":"api_retry"}))
            .0
            .is_empty()
    );

    // 3) 同前缀单块连续确认（Draft::confirm 优先匹配未确认后缀），避免第二块卡死导致误回滚。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m3"}}),
    );
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "index":0, "delta":{"type":"text_delta", "text":"ok"}}),
    );
    parser.push(&assistant("m3", json!([{"type":"text", "text":"ok"}])));
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "index":1, "delta":{"type":"text_delta", "text":"ok"}}),
    );
    parser.push(&assistant("m3", json!([{"type":"text", "text":"ok"}])));
    assert!(
        parser
            .push(&json!({"type":"system", "subtype":"api_retry"}))
            .0
            .is_empty()
    );

    // 4) `<synthetic>` 严禁重置 output.begin 或泄漏流式正文。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m4", "model":"claude-sonnet"}}),
    );
    delta(&mut parser, "真实回复");
    stream(&mut parser, json!({"type":"message_stop"}));
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"syn", "model":"<synthetic>"}}),
    );
    assert!(
        stream(
            &mut parser,
            json!({"type":"content_block_delta", "delta":{"type":"text_delta", "text":"合成杂音"}}),
        )
        .is_empty()
    );
    stream(&mut parser, json!({"type":"message_stop"}));
    let (res_ev, _) = parser.push(&json!({"type":"result", "result":"真实回复"}));
    assert!(
        res_ev.is_empty(),
        "<synthetic> 不得清空前步 emitted 导致 result 重复吐字: {res_ev:?}"
    );

    // 5) 多步工具轮仅通过流式发射步 1（无 assistant 帧）后执行工具：result 重复步 1 正文不重发，新正文则补发。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m5"}}),
    );
    delta(&mut parser, "第一步正文");
    stream(
        &mut parser,
        json!({"type":"content_block_start", "content_block":{"type":"tool_use", "id":"t2", "name":"Bash", "input":{"command":"pwd"}}}),
    );
    stream(&mut parser, json!({"type":"message_stop"}));
    parser.push(
        &json!({"type":"user", "message":{"content":[{"type":"tool_result", "tool_use_id":"t2"}]}}),
    );
    let (dup_res, _) = parser.push(&json!({"type":"result", "result":"第一步正文"}));
    assert!(
        dup_res.is_empty(),
        "result 重复上步已落定正文不得重发: {dup_res:?}"
    );

    // 6) 正常流（无 message_delta，直接 message_stop -> result）不得误撤回。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m6"}}),
    );
    delta(&mut parser, "正常收尾");
    assert!(stream(&mut parser, json!({"type":"message_stop"})).is_empty());
    let (ok_res, finish) = parser.push(&json!({"type":"result", "result":"正常收尾"}));
    assert!(ok_res.is_empty());
    assert!(matches!(finish, Some((true, None, _))));

    // 7) 合成 abandoned_blocks + 重复 api_retry 只撤回一次。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m7"}}),
    );
    delta(&mut parser, "半截A");
    let ab = stream(
        &mut parser,
        json!({"type":"message_stop", "abandoned_blocks":[0]}),
    );
    assert!(matches!(
        ab.as_slice(),
        [DriverEvent::StreamRollback {
            channel: StreamChannel::Text,
            chars: 3
        }]
    ));
    assert!(
        parser
            .push(&json!({"type":"system", "subtype":"api_retry"}))
            .0
            .is_empty()
    );
}

#[test]
fn interleaved_confirm_preserves_trailing_other_channel_and_duplicate_snapshot_never_double_confirms()
 {
    let think = |p: &mut ClaudeTurnParser, t: &str| {
        stream(
            p,
            json!({"type":"content_block_delta", "delta":{"type":"thinking_delta", "thinking":t}}),
        );
    };
    let retry = json!({"type":"system", "subtype":"api_retry"});

    // 1) Thinking("思A") -> Text("正B") -> Thinking("思C")：确认 Text 仅封口前置 "思A"，保留尾部 "思C"。
    let mut parser = ClaudeTurnParser::new(None);
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-inter-1"}}),
    );
    think(&mut parser, "思A");
    delta(&mut parser, "正B");
    think(&mut parser, "思C");
    assert!(
        parser
            .push(&assistant(
                "m-inter-1",
                json!([{"type":"text", "text":"正B"}])
            ))
            .0
            .is_empty()
    );
    let rb = parser.push(&retry).0;
    assert!(
        matches!(
            rb.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Thinking,
                chars: 2
            }]
        ),
        "{rb:?}"
    );

    // 2) Text("正A") -> Thinking("思B") -> Text("正C")：确认 Thinking 封口 "正A"，迟到 "正A" 快照不得吞掉 "正C"。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-inter-2"}}),
    );
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "index":0, "delta":{"type":"text_delta", "text":"正A"}}),
    );
    think(&mut parser, "思B");
    stream(
        &mut parser,
        json!({"type":"content_block_delta", "index":2, "delta":{"type":"text_delta", "text":"正C"}}),
    );
    assert!(
        parser
            .push(&assistant(
                "m-inter-2",
                json!([{"type":"thinking", "thinking":"思B"}])
            ))
            .0
            .is_empty()
    );
    assert!(
        parser
            .push(&assistant(
                "m-inter-2",
                json!([{"type":"text", "index":0, "text":"正A"}])
            ))
            .0
            .is_empty()
    );
    let rb2 = parser.push(&retry).0;
    assert!(
        matches!(
            rb2.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 2
            }]
        ),
        "{rb2:?}"
    );

    // 3) 同块 "okok" 遇重复前缀快照 "ok" 两次，绝不得双确认第二个 "ok"。
    parser.reset_turn();
    stream(
        &mut parser,
        json!({"type":"message_start", "message":{"id":"m-dup"}}),
    );
    delta(&mut parser, "ok");
    delta(&mut parser, "ok");
    let snap = assistant("m-dup", json!([{"type":"text", "text":"ok"}]));
    assert!(parser.push(&snap).0.is_empty() && parser.push(&snap).0.is_empty());
    let rb3 = parser.push(&retry).0;
    assert!(
        matches!(
            rb3.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 2
            }]
        ),
        "{rb3:?}"
    );
}
