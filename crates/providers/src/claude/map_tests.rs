use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

fn start_msg(model: Option<&str>, usage: Option<Value>) -> Value {
    let message = json!({"model":model,"usage":usage});
    json!({
        "type": "stream_event",
        "event": { "type": "message_start", "message": message }
    })
}

fn delta_msg(output_tokens: u64) -> Value {
    json!({
        "type": "stream_event",
        "event": { "type": "message_delta", "usage": { "output_tokens": output_tokens } }
    })
}

fn stop_msg() -> Value {
    json!({ "type": "stream_event", "event": { "type": "message_stop" } })
}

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
                ..TurnUsage::default()
            })
        ))
    );
}

#[test]
fn measures_streamed_request_instead_of_turn_totals_and_ignores_cost_field() {
    let mut parser = ClaudeTurnParser::new(None);
    let t0 = Instant::now();
    let (first, _) = parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({
                "input_tokens": 10_000,
                "cache_read_input_tokens": 52_000,
                "cache_creation_input_tokens": 6_000,
                "output_tokens": 1
            })),
        ),
        t0,
    );
    assert!(matches!(
        first.as_slice(),
        [DriverEvent::ContextUpdated { used: 68_001, .. }]
    ));
    parser.push_at(&delta_msg(882), t0 + Duration::from_millis(600));
    let (last, _) = parser.push_at(&stop_msg(), t0 + Duration::from_millis(750));
    assert!(matches!(
        last.as_slice(),
        [DriverEvent::ContextUpdated { used: 68_882, .. }]
    ));
    let (events, finish) = parser.push_at(
        &json!({
            "type": "result",
            "usage": { "input_tokens": 660_343, "output_tokens": 2_703 },
            "total_cost_usd": 0.635420,
            "modelUsage": {
                "claude-sonnet": { "contextWindow": 1_000_000 },
                "other": { "contextWindow": 2_000_000 }
            }
        }),
        t0 + Duration::from_millis(760),
    );
    assert!(matches!(
        events.as_slice(),
        [DriverEvent::ContextUpdated {
            used: 68_882,
            limit: Some(1_000_000)
        }]
    ));
    assert_eq!(
        finish,
        Some((
            true,
            None,
            Some(TurnUsage {
                input_tokens: 660_343,
                output_tokens: 2_703,
                total_tokens: 663_046,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                inference_totals: None,
                inferences: Some(vec![TurnInference {
                    model: Some("claude-sonnet".into()),
                    input_tokens: 68_000,
                    output_tokens: 882,
                    cache_read_tokens: 52_000,
                    cache_creation_tokens: 6_000,
                    stream_ms: Some(750),
                }]),
            })
        ))
    );
}

#[test]
fn records_multi_step_inferences_filtering_subagents_synthetic_and_capping_at_64() {
    let mut parser = ClaudeTurnParser::new(None);
    let t0 = Instant::now();

    // 第 1 步主会话推理，中途穿插子代理完整流，不得污染主会话计时、计数或明细。
    parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({
                "input_tokens": 1_000,
                "cache_read_input_tokens": 4_000,
                "cache_creation_input_tokens": 500,
                "output_tokens": 1
            })),
        ),
        t0,
    );
    parser.push_at(
        &json!({
            "type": "stream_event",
            "parent_tool_use_id": "toolu_sub_1",
            "event": {
                "type": "message_start",
                "message": { "model": "claude-haiku", "usage": { "input_tokens": 200, "output_tokens": 1 } }
            }
        }),
        t0 + Duration::from_millis(100),
    );
    parser.push_at(
        &json!({
            "type": "stream_event",
            "parent_tool_use_id": "toolu_sub_1",
            "event": { "type": "message_delta", "usage": { "output_tokens": 50 } }
        }),
        t0 + Duration::from_millis(200),
    );
    parser.push_at(
        &json!({
            "type": "stream_event",
            "parent_tool_use_id": "toolu_sub_1",
            "event": { "type": "message_stop" }
        }),
        t0 + Duration::from_millis(210),
    );
    // 重复的 message_delta 不重复累加。
    parser.push_at(&delta_msg(40), t0 + Duration::from_millis(380));
    parser.push_at(&delta_msg(40), t0 + Duration::from_millis(400));
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(420));
    // 重复的 message_stop 不重复记录步骤。
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(430));

    // <synthetic> 伪响应必须过滤。
    parser.push_at(
        &start_msg(
            Some("<synthetic>"),
            Some(json!({ "input_tokens": 100, "output_tokens": 1 })),
        ),
        t0 + Duration::from_millis(500),
    );
    parser.push_at(&delta_msg(10), t0 + Duration::from_millis(550));
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(600));

    // 第 2 步缺 model 且流式耗时为 0ms（未知），不得借用上一步 model 也不得伪造耗时。
    let t2 = t0 + Duration::from_millis(700);
    parser.push_at(
        &start_msg(
            None,
            Some(json!({ "input_tokens": 2_000, "cache_read_input_tokens": 5_000 })),
        ),
        t2,
    );
    parser.push_at(&delta_msg(25), t2);
    parser.push_at(&stop_msg(), t2);

    // 整轮 result.usage 含子代理等额外消耗，大于逐次之和，不得被逐次之和覆盖。
    let (_, finish) = parser.push_at(
        &json!({
            "type": "result",
            "usage": {
                "input_tokens": 5_000,
                "cache_read_input_tokens": 12_000,
                "cache_creation_input_tokens": 500,
                "output_tokens": 150
            }
        }),
        t2 + Duration::from_millis(10),
    );
    let Some((true, None, Some(usage))) = finish else {
        panic!("预期返回有效整轮用量");
    };
    assert_eq!(usage.input_tokens, 17_500);
    assert_eq!(usage.output_tokens, 150);
    assert_eq!(usage.total_tokens, 17_650);
    assert_eq!(
        usage.inferences,
        Some(vec![
            TurnInference {
                model: Some("claude-sonnet".into()),
                input_tokens: 5_500,
                output_tokens: 40,
                cache_read_tokens: 4_000,
                cache_creation_tokens: 500,
                stream_ms: Some(420),
            },
            TurnInference {
                model: None,
                input_tokens: 7_000,
                output_tokens: 25,
                cache_read_tokens: 5_000,
                cache_creation_tokens: 0,
                stream_ms: None,
            },
        ])
    );

    // 验证单轮超过 64 步时只保留前 64 步。
    parser.reset_turn();
    for i in 0..(MAX_TURN_INFERENCES + 5) {
        let base = t0 + Duration::from_millis((i as u64 + 1) * 100);
        parser.push_at(
            &start_msg(
                Some("claude-sonnet"),
                Some(json!({ "input_tokens": (i as u64) + 1 })),
            ),
            base,
        );
        parser.push_at(&delta_msg((i as u64) + 2), base + Duration::from_millis(10));
        parser.push_at(&stop_msg(), base + Duration::from_millis(20));
    }
    let (_, capped) = parser.push_at(
        &json!({ "type": "result", "usage": { "input_tokens": 9999, "output_tokens": 9999 } }),
        t0 + Duration::from_secs(20),
    );
    let usage = capped.and_then(|(_, _, u)| u).expect("用量");
    let raw = serde_json::to_value(&usage).expect("序列化");
    assert_eq!(
        raw["inference_totals"],
        json!({"steps":69,"output_tokens":2484,"stream_ms":1380})
    );
    let steps = usage.inferences.unwrap_or_default();
    assert_eq!(steps.len(), MAX_TURN_INFERENCES);
    assert_eq!(steps[0].input_tokens, 1);
    assert_eq!(
        steps[MAX_TURN_INFERENCES - 1].input_tokens,
        MAX_TURN_INFERENCES as u64
    );
}

#[test]
fn skips_incomplete_unclosed_fallback_steps_and_isolates_turns() {
    let mut parser = ClaudeTurnParser::new(None);
    let t0 = Instant::now();

    // 1. 缺 message_delta.output_tokens（仅有 message_start 的占位 output=1）不得造样本。
    parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({ "input_tokens": 1_000, "output_tokens": 1 })),
        ),
        t0,
    );
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(400));

    // 2. 缺原始 input_tokens（仅有缓存子集与 message_delta.output_tokens）仍保持水位逻辑，但不得造逐次明细。
    let (cache_ctx, _) = parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({ "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 500 })),
        ),
        t0 + Duration::from_millis(500),
    );
    assert!(matches!(
        cache_ctx.as_slice(),
        [DriverEvent::ContextUpdated { used: 4_500, .. }]
    ));
    parser.push_at(&delta_msg(60), t0 + Duration::from_millis(850));
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(900));

    // 3. 非流式 assistant 回退仅更新上下文水位，不造逐次推理样本。
    let (ctx, _) = parser.push_at(
        &json!({
            "type": "assistant",
            "message": {
                "model": "claude-sonnet",
                "usage": { "input_tokens": 2_000, "output_tokens": 30 },
                "content": [{ "type": "text", "text": "fallback" }]
            }
        }),
        t0 + Duration::from_millis(1_000),
    );
    assert!(
        ctx.iter()
            .any(|e| matches!(e, DriverEvent::ContextUpdated { used: 2_030, .. }))
    );

    // 4. 未闭合（缺 message_stop 即到达 result）不造样本。
    parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({ "input_tokens": 3_000, "output_tokens": 1 })),
        ),
        t0 + Duration::from_millis(1_100),
    );
    parser.push_at(&delta_msg(80), t0 + Duration::from_millis(1_500));

    let (_, finish1) = parser.push_at(
        &json!({ "type": "result", "usage": { "input_tokens": 5_000, "output_tokens": 110 } }),
        t0 + Duration::from_millis(1_600),
    );
    assert_eq!(
        finish1.and_then(|(_, _, u)| u),
        Some(TurnUsage {
            input_tokens: 5_000,
            output_tokens: 110,
            total_tokens: 5_110,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            ..TurnUsage::default()
        })
    );

    // 5. 整轮 result 缺少有效 token 用量（即便有闭合步和 total_cost_usd）不得造 TurnUsage。
    parser.reset_turn();
    parser.push_at(
        &start_msg(Some("claude-sonnet"), Some(json!({ "input_tokens": 800 }))),
        t0 + Duration::from_millis(2_000),
    );
    parser.push_at(&delta_msg(20), t0 + Duration::from_millis(2_400));
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(2_450));
    let (_, finish2) = parser.push_at(
        &json!({ "type": "result", "total_cost_usd": 0.12 }),
        t0 + Duration::from_millis(2_500),
    );
    assert_eq!(finish2, Some((true, None, None)));

    // 6. 不串轮：即使未显式调 reset_turn，上一轮残留步骤绝不会串入下一轮。
    let (_, finish3) = parser.push_at(
        &json!({ "type": "result", "usage": { "input_tokens": 400, "output_tokens": 10 } }),
        t0 + Duration::from_millis(2_600),
    );
    assert_eq!(
        finish3.and_then(|(_, _, u)| u).and_then(|u| u.inferences),
        None
    );

    // 7. 轮内打断未闭合流后 reset_turn，新轮的孤立 message_stop 不得闭合旧轮残留。
    parser.push_at(
        &start_msg(Some("claude-sonnet"), Some(json!({ "input_tokens": 900 }))),
        t0 + Duration::from_millis(3_000),
    );
    parser.push_at(&delta_msg(30), t0 + Duration::from_millis(3_400));
    parser.reset_turn();
    parser.push_at(&stop_msg(), t0 + Duration::from_millis(3_500));
    let (_, finish4) = parser.push_at(
        &json!({ "type": "result", "usage": { "input_tokens": 900, "output_tokens": 30 } }),
        t0 + Duration::from_millis(3_600),
    );
    assert_eq!(
        finish4.and_then(|(_, _, u)| u).and_then(|u| u.inferences),
        None
    );
}

#[test]
fn same_message_id_multi_block_assistant_frames_keep_all_text_and_dedup_exact_copy() {
    let mut parser = ClaudeTurnParser::default();
    let mk = |t: &str| json!({ "type": "assistant", "message": { "id": "m1", "content": [{ "type": "text", "text": t }] } });
    let (e1, _) = parser.push(&mk("第一段"));
    let (e2, _) = parser.push(&mk("第一段"));
    let (e3, _) = parser.push(&mk("第二段"));
    assert!(matches!(e1.as_slice(), [DriverEvent::TextDelta { text }] if text == "第一段"));
    assert!(e2.is_empty());
    assert!(matches!(e3.as_slice(), [DriverEvent::TextDelta { text }] if text == "第二段"));
}

#[test]
fn thinking_seal_advances_text_output_preventing_result_dup_and_out_of_order_rollback() {
    use mesh_protocol::StreamChannel;

    let mut parser = ClaudeTurnParser::new(None);
    let push_stream = |p: &mut ClaudeTurnParser, event: Value| {
        p.push(&json!({"type": "stream_event", "event": event})).0
    };
    let retry = json!({"type": "system", "subtype": "api_retry"});

    // 故障 A：Thinking("思B") 前置封口 "正A" 后同步推进 TextOutput；api_retry 仅回滚 "正C"，
    // 随后 result("正A") 绝不得重复吐字。
    push_stream(
        &mut parser,
        json!({"type": "message_start", "message": {"id": "m-fa"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "正A"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "thinking_delta", "thinking": "思B"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "text_delta", "text": "正C"}}),
    );
    assert!(parser.push(&json!({"type": "assistant", "message": {"id": "m-fa", "content": [{"type": "thinking", "thinking": "思B"}]}})).0.is_empty());
    let rb = parser.push(&retry).0;
    assert!(
        matches!(
            rb.as_slice(),
            [DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 2
            }]
        ),
        "{rb:?}"
    );
    let (res_ev, finish) = parser.push(&json!({"type": "result", "result": "正A"}));
    assert!(
        res_ev.is_empty(),
        "已由 Thinking 前置封口的正文不得在 result 中重复吐字: {res_ev:?}"
    );
    assert!(matches!(finish, Some((true, None, _))));

    // 故障 B：Thinking 封口块 0("正A") 后，乱序到达单块快照确认块 2("正C")，
    // 后续 api_retry 绝不得误回滚已确认的 "正C"。
    parser.reset_turn();
    push_stream(
        &mut parser,
        json!({"type": "message_start", "message": {"id": "m-fb"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "正A"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "thinking_delta", "thinking": "思B"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "text_delta", "text": "正C"}}),
    );
    assert!(parser.push(&json!({"type": "assistant", "message": {"id": "m-fb", "content": [{"type": "thinking", "thinking": "思B"}]}})).0.is_empty());
    assert!(parser.push(&json!({"type": "assistant", "message": {"id": "m-fb", "content": [{"type": "text", "index": 2, "text": "正C"}]}})).0.is_empty());
    assert!(
        parser.push(&retry).0.is_empty(),
        "乱序单块确认后已确认正文不得被误回滚"
    );
}

#[test]
fn assistant_draft_replacement_never_rolls_back_text_across_thinking() {
    let push_stream = |p: &mut ClaudeTurnParser, event: Value| {
        p.push(&json!({"type": "stream_event", "event": event})).0
    };
    // 1) Text("草稿") -> Thinking("思考") -> assistant 替换正文为 "终稿"：
    //    Text 已被 Thinking 压在栈下，绝不得发射跨通道 StreamRollback(Text)。
    let mut parser = ClaudeTurnParser::new(None);
    push_stream(
        &mut parser,
        json!({"type": "message_start", "message": {"id": "m-cross"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "草稿"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "thinking_delta", "thinking": "思考"}}),
    );
    let (ev, _) = parser.push(&json!({
        "type": "assistant",
        "message": {"id": "m-cross", "content": [{"type": "text", "index": 0, "text": "终稿"}]}
    }));
    assert!(
        !ev.iter()
            .any(|e| matches!(e, DriverEvent::StreamRollback { .. })),
        "跨 thinking 时不得发射 StreamRollback(Text): {ev:?}"
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { text } if text == "终稿")),
        "应原地封口并下发新正文: {ev:?}"
    );

    // 2) Text("草稿") 独占栈顶时仍应正常回滚后再发射 "终稿"。
    parser.reset_turn();
    push_stream(
        &mut parser,
        json!({"type": "message_start", "message": {"id": "m-top"}}),
    );
    push_stream(
        &mut parser,
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "草稿"}}),
    );
    let (ev2, _) = parser.push(&json!({
        "type": "assistant",
        "message": {"id": "m-top", "content": [{"type": "text", "index": 0, "text": "终稿"}]}
    }));
    assert!(matches!(
        ev2.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: StreamChannel::Text,
                chars: 2
            },
            DriverEvent::TextDelta { text }
        ] if text == "终稿"
    ));
}

#[test]
fn pending_tool_blocks_and_started_tools_enforce_512_cap() {
    use crate::claude::stream::MAX_TRACKED_ITEMS;
    let mut parser = ClaudeTurnParser::new(None);
    for idx in 0..(MAX_TRACKED_ITEMS + 20) {
        parser.push(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "index": idx,
                "content_block": { "type": "tool_use", "id": format!("t-{idx}"), "name": "Read" }
            }
        }));
    }
    assert_eq!(parser.pending_tool_blocks.len(), MAX_TRACKED_ITEMS);
    let mut emitted = 0usize;
    for idx in 0..(MAX_TRACKED_ITEMS + 20) {
        let evs = parser.push(&json!({
            "type": "assistant",
            "message": { "id": "m-cap", "content": [{ "type": "tool_use", "id": format!("s-{idx}"), "name": "Read" }] }
        })).0;
        emitted += evs.len();
    }
    assert_eq!(emitted, MAX_TRACKED_ITEMS);
}
