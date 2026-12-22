use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

fn start_msg(model: Option<&str>, usage: Option<Value>) -> Value {
    let mut message = serde_json::Map::new();
    if let Some(m) = model {
        message.insert("model".into(), json!(m));
    }
    if let Some(u) = usage {
        message.insert("usage".into(), u);
    }
    json!({
        "type": "stream_event",
        "event": { "type": "message_start", "message": Value::Object(message) }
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
                inferences: None,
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
    let steps = capped
        .and_then(|(_, _, u)| u)
        .and_then(|u| u.inferences)
        .unwrap_or_default();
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
            inferences: None,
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
fn rolls_back_abandoned_drafts_on_api_retry_and_abandoned_blocks() {
    let mut parser = ClaudeTurnParser::new(None);
    let t0 = Instant::now();

    // 场景 1：思考+正文流式半截收到 system/api_retry，先撤正文再撤思考，且废流不入 inferences。
    parser.push_at(
        &start_msg(
            Some("claude-sonnet"),
            Some(json!({ "input_tokens": 1000, "output_tokens": 1 })),
        ),
        t0,
    );
    let _ = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "废思考" } }
        }),
        t0 + Duration::from_millis(50),
    );
    let _ = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "废正文🚀" } }
        }),
        t0 + Duration::from_millis(100),
    );
    let (retry_events, _) = parser.push_at(
        &json!({ "type": "system", "subtype": "api_retry", "attempt": 1 }),
        t0 + Duration::from_millis(200),
    );
    assert!(matches!(
        retry_events.as_slice(),
        [
            DriverEvent::StreamRollback {
                channel: mesh_protocol::StreamChannel::Text,
                chars: 4
            },
            DriverEvent::StreamRollback {
                channel: mesh_protocol::StreamChannel::Thinking,
                chars: 3
            }
        ]
    ));

    // 重试降级为非流式 assistant 帧时，不得被已撤回草稿的 streamed_text 脏标记吞掉。
    let (fallback, _) = parser.push_at(
        &json!({
            "type": "assistant",
            "message": { "id": "msg_ok", "content": [{ "type": "text", "text": "重试成功" }] }
        }),
        t0 + Duration::from_millis(300),
    );
    assert!(matches!(
        fallback.as_slice(),
        [DriverEvent::TextDelta { text }] if text == "重试成功"
    ));

    // 同 message.id 拆块重发 assistant 与 result 回退均不得重复输出。
    let (dup_asst, _) = parser.push_at(
        &json!({
            "type": "assistant",
            "message": { "id": "msg_ok", "content": [{ "type": "text", "text": "重试成功" }] }
        }),
        t0 + Duration::from_millis(310),
    );
    assert!(dup_asst.is_empty());

    // 场景 2：合成 message_stop(abandoned_blocks) 后紧跟 api_retry，只撤回一次不重复撤回。
    parser.push_at(
        &start_msg(Some("claude-sonnet"), None),
        t0 + Duration::from_millis(400),
    );
    let _ = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "半截A" } }
        }),
        t0 + Duration::from_millis(410),
    );
    let (abandoned, _) = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "message_stop", "abandoned_blocks": [0] }
        }),
        t0 + Duration::from_millis(420),
    );
    assert!(matches!(
        abandoned.as_slice(),
        [DriverEvent::StreamRollback {
            channel: mesh_protocol::StreamChannel::Text,
            chars: 3
        }]
    ));
    let (dup_retry, _) = parser.push_at(
        &json!({ "type": "system", "subtype": "api_retry", "attempt": 2 }),
        t0 + Duration::from_millis(430),
    );
    assert!(dup_retry.is_empty());

    // 场景 3：无 message_delta 的合成 message_stop 后跟 api_retry，经 unconfirmed_draft 精准撤回。
    parser.push_at(
        &start_msg(Some("claude-sonnet"), None),
        t0 + Duration::from_millis(500),
    );
    let _ = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "半截B" } }
        }),
        t0 + Duration::from_millis(510),
    );
    let (stop_ev, _) = parser.push_at(&stop_msg(), t0 + Duration::from_millis(520));
    assert!(stop_ev.is_empty());
    let (late_retry, _) = parser.push_at(
        &json!({ "type": "system", "subtype": "api_retry", "attempt": 3 }),
        t0 + Duration::from_millis(530),
    );
    assert!(matches!(
        late_retry.as_slice(),
        [DriverEvent::StreamRollback {
            channel: mesh_protocol::StreamChannel::Text,
            chars: 3
        }]
    ));

    // 场景 4：正常流（无 message_delta，直接 message_stop -> result）不得误撤回。
    parser.push_at(
        &start_msg(Some("claude-sonnet"), None),
        t0 + Duration::from_millis(600),
    );
    let _ = parser.push_at(
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "正常收尾" } }
        }),
        t0 + Duration::from_millis(610),
    );
    assert!(
        parser
            .push_at(&stop_msg(), t0 + Duration::from_millis(620))
            .0
            .is_empty()
    );
    let (res_ev, finish) = parser.push_at(
        &json!({ "type": "result", "result": "正常收尾" }),
        t0 + Duration::from_millis(630),
    );
    assert!(res_ev.is_empty());
    assert!(matches!(finish, Some((true, None, _))));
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
