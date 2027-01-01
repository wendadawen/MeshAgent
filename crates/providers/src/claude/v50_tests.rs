//! v0.8.50 回归测试（流式解析、工具分片、Usage、结果分类、额度与探活）。

use mesh_protocol::{ErrorCode, StreamChannel};
use serde_json::json;

use super::dynamic::parse_initialize_models_with_1m_map;
use super::map::ClaudeTurnParser;
use super::probe::{ClaudeInitCache, ProbeSnapshot};
use super::quota::{
    ClaudeQuotaCache, apply_probe_snapshot, parse_auth_status,
    parse_claude_rate_limits_with_overage,
};
use super::result_class::classify_result;
use super::usage::{parse_context_window, parse_get_usage_response, scoped_seven_day_bucket_meta};
use crate::quota::{now_epoch_ms, quota_bucket};
use crate::traits::DriverEvent;

#[test]
fn v50_628_consumed_results_dedups_within_turn_and_clears_on_reset() {
    let mut parser = ClaudeTurnParser::new(None);
    let r = json!({"type":"result","uuid":"same-uuid","result":"ok"});
    assert!(parser.push(&r).1.is_some());
    // 同轮重复帧仍被去重。
    assert!(parser.push(&r).1.is_none());
    // reset_turn 与重启清理后，后续轮次复用同 uuid 不得吞掉 TurnFinished。
    parser.reset_turn();
    assert!(parser.push(&r).1.is_some());
    parser.clear_consumed_results();
    assert!(parser.push(&r).1.is_some());
}

#[test]
fn v50_982_input_json_delta_emits_tool_started_without_assistant_snapshot() {
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(&json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "tool_use", "id": "call-json", "name": "Bash", "input": {} }
        }
    }));
    parser.push(&json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "input_json_delta", "partial_json": "{\"command\":\"ec" }
        }
    }));
    parser.push(&json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "input_json_delta", "partial_json": "ho hi\"}" }
        }
    }));
    let (started, _) = parser.push(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_stop", "index": 0 }
    }));
    assert!(matches!(
        started.as_slice(),
        [DriverEvent::ToolStarted { call_id, name, input_summary }]
            if call_id == "call-json" && name == "Bash" && input_summary.contains("echo hi")
    ));
    let (finished, _) = parser.push(&json!({
        "type": "user",
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "call-json", "content": "hi" }] }
    }));
    assert!(matches!(
        finished.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, .. }] if call_id == "call-json"
    ));
}

#[test]
fn v50_983_and_372_text_matching_avoids_doubling_and_rolls_back_replaced_draft() {
    // V50-983：前导 thinking 占去 pos=0 时缺显式 index 的快照不得按 pos 错配翻倍正文。
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(
        &json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}),
    );
    parser.push(&json!({
        "type":"stream_event",
        "event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello world"}}
    }));
    let (ev, _) = parser.push(&json!({
        "type":"assistant",
        "message":{
            "id":"m1",
            "content":[
                {"type":"thinking","thinking":"hmm"},
                {"type":"text","text":"Hello world"}
            ]
        }
    }));
    assert!(ev.is_empty(), "不应重复发射正文: {ev:?}");

    // V50-372：快照完全替换流式草稿时须先发 StreamRollback 再发新正文。
    let mut p2 = ClaudeTurnParser::new(None);
    p2.push(&json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m2"}}}));
    p2.push(&json!({
        "type":"stream_event",
        "event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"draft"}}
    }));
    let (ev2, _) = p2.push(&json!({
        "type":"assistant",
        "message":{"id":"m2","content":[{"type":"text","text":"replaced"}]}
    }));
    assert!(matches!(
        ev2.as_slice(),
        [
            DriverEvent::StreamRollback { channel: StreamChannel::Text, chars: 5 },
            DriverEvent::TextDelta { text }
        ] if text == "replaced"
    ));
}

#[test]
fn serial_tools_free_slots_without_replaying_completed_calls() {
    let mut parser = ClaudeTurnParser::new(None);
    for id in 0..=super::stream::MAX_TRACKED_ITEMS {
        let id = format!("edit-{id}");
        let start = json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":"Edit","input":{"file_path":"x","old_string":"old","new_string":"new"}}]}});
        assert!(
            matches!(parser.push(&start).0.as_slice(),[DriverEvent::ToolStarted{call_id,..}] if call_id==&id),
            "{id}"
        );
        let done =
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id}]}});
        assert!(
            matches!(parser.push(&done).0.as_slice(),[DriverEvent::ToolFinished{call_id,ok:true,output_summary,..}] if call_id==&id && output_summary.contains("+new"))
        );
        assert!(parser.push(&start).0.is_empty());
        assert!(parser.push(&done).0.is_empty());
    }
}

#[test]
fn v50_080_continuation_after_tool_result_with_same_message_id_is_emitted() {
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(
        &json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"same"}}}),
    );
    parser.push(&json!({
        "type":"assistant",
        "message":{"id":"same","content":[{"type":"text","text":"前段"},{"type":"tool_use","id":"t1","name":"Read","input":{}}]}
    }));
    parser.push(&json!({"type":"stream_event","event":{"type":"message_stop"}}));
    parser.push(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}));
    let (ev, _) = parser.push(&json!({
        "type":"assistant",
        "message":{"id":"same","content":[{"type":"text","text":"前段"},{"type":"text","text":"后段"}]}
    }));
    assert!(matches!(ev.as_slice(), [DriverEvent::TextDelta { text }] if text == "后段"));
}

#[test]
fn v50_984_and_990_atomic_input_triple_and_assistant_only_inference() {
    // V50-984：缓存命中迁移不得独立 .max() 双倍虚增水位。
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(&json!({
        "type":"stream_event",
        "event":{
            "type":"message_start",
            "message":{
                "id":"m-cache",
                "model":"claude-sonnet-4-6",
                "usage":{"input_tokens":50000,"cache_read_input_tokens":0,"output_tokens":1}
            }
        }
    }));
    parser.push(&json!({
        "type":"stream_event",
        "event":{
            "type":"message_delta",
            "delta":{"stop_reason":"end_turn"},
            "usage":{"input_tokens":1000,"cache_read_input_tokens":49000,"output_tokens":100}
        }
    }));
    let (stop_ev, _) = parser.push(&json!({"type":"stream_event","event":{"type":"message_stop"}}));
    assert!(matches!(
        stop_ev.as_slice(),
        [DriverEvent::ContextUpdated { used: 50100, .. }]
    ));

    // V50-990：仅通过 assistant.usage 上报正数 output_tokens（缺 message_delta）仍产生 TurnInference。
    let mut p2 = ClaudeTurnParser::new(None);
    p2.push(&json!({
        "type":"stream_event",
        "event":{"type":"message_start","message":{"id":"m-asst","model":"claude-sonnet-4-6","usage":{"input_tokens":2000}}}
    }));
    p2.push(&json!({
        "type":"assistant",
        "message":{"id":"m-asst","model":"claude-sonnet-4-6","usage":{"input_tokens":2000,"output_tokens":80},"content":[{"type":"text","text":"hi"}]}
    }));
    p2.push(&json!({"type":"stream_event","event":{"type":"message_stop"}}));
    let (_, finish) =
        p2.push(&json!({"type":"result","usage":{"input_tokens":2000,"output_tokens":80}}));
    let (_, _, usage) = finish.expect("finish");
    let inferences = usage.expect("usage").inferences.expect("inferences");
    assert_eq!(inferences.len(), 1);
    assert_eq!(inferences[0].output_tokens, 80);
}

#[test]
fn v50_369_987_991_tool_id_normalization_parallel_edit_and_cap() {
    // V50-369：空/缺失/数值工具 ID 不发生碰撞且不会吞掉后续工具。
    let mut parser = ClaudeTurnParser::new(None);
    let (ev, _) = parser.push(&json!({
        "type":"assistant",
        "message":{"id":"m1","content":[
            {"type":"tool_use","id":1,"name":"Bash","input":{"command":"a"}},
            {"type":"tool_use","id":"1","name":"Bash","input":{"command":"b"}},
            {"type":"tool_use","id":"","name":"Bash","input":{"command":"c"}},
            {"type":"tool_use","name":"Bash","input":{"command":"d"}}
        ]}
    }));
    let ids: Vec<String> = ev
        .into_iter()
        .filter_map(|e| match e {
            DriverEvent::ToolStarted { call_id, .. } => Some(call_id),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 4);
    let uniq: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(uniq.len(), 4, "ids should be distinct: {ids:?}");

    // V50-987：同帧并行 Edit 缺 toolUseId 时，call-1 不得抢占顶层 structuredPatch。
    let mut p_edit = ClaudeTurnParser::new(None);
    p_edit.push(&json!({
        "type":"assistant",
        "message":{"id":"me","content":[
            {"type":"tool_use","id":"call-1","name":"Edit","input":{"file_path":"a.rs","old_string":"x","new_string":"y"}},
            {"type":"tool_use","id":"call-2","name":"Edit","input":{"file_path":"a.rs","old_string":"m","new_string":"n"}}
        ]}
    }));
    let (res_ev, _) = p_edit.push(&json!({
        "type":"user",
        "toolUseResult":{"filePath":"a.rs","structuredPatch":[{"oldStart":10,"oldLines":1,"newStart":10,"newLines":1,"lines":["-m","+n"]}]},
        "message":{"content":[
            {"type":"tool_result","tool_use_id":"call-1","content":"ok1"},
            {"type":"tool_result","tool_use_id":"call-2","content":"ok2"}
        ]}
    }));
    assert!(matches!(
        &res_ev[0],
        DriverEvent::ToolFinished { call_id, output_summary, .. }
            if call_id == "call-1" && !output_summary.contains("-m")
    ));

    // V50-991：超过 64 个并发 Edit 仍追踪第 65 个兜底 diff。
    let mut p_many = ClaudeTurnParser::new(None);
    let blocks: Vec<_> = (0..66)
        .map(|i| {
            json!({
                "type":"tool_use",
                "id":format!("e-{i}"),
                "name":"Edit",
                "input":{"file_path":format!("f{i}.rs"),"old_string":"old","new_string":"new"}
            })
        })
        .collect();
    p_many.push(&json!({"type":"assistant","message":{"id":"mm","content":blocks}}));
    let (fin65, _) = p_many.push(&json!({
        "type":"user",
        "message":{"content":[{"type":"tool_result","tool_use_id":"e-65","content":"done"}]}
    }));
    assert!(matches!(
        fin65.as_slice(),
        [DriverEvent::ToolFinished { call_id, output_summary, .. }]
            if call_id == "e-65" && output_summary.contains("-old") && output_summary.contains("+new")
    ));
}

#[test]
fn v50_076_077_078_079_result_class_and_usage_edges() {
    // V50-076：畸形 api_error_status=429.0、对象数组 errors、字符串 is_error="true"。
    let c1 = classify_result(&json!({"type":"result","api_error_status":429.0,"result":"ok"}));
    assert!(c1.is_error);
    assert_eq!(c1.error_code, Some(ErrorCode::RateLimited));
    // V50-077：不得盲取 `"ok"` 覆盖 HTTP 429 默认提示。
    assert!(c1.message.unwrap_or_default().contains("429"));

    let c2 = classify_result(
        &json!({"type":"result","subtype":"success","errors":[{"message":"boom"}]}),
    );
    assert!(c2.is_error);
    assert!(c2.message.unwrap_or_default().contains("boom"));

    let c3 = classify_result(
        &json!({"type":"result","subtype":"success","is_error":"true","result":"bad"}),
    );
    assert!(c3.is_error);

    // tool_result 字符串 is_error="true" 也须判为 ok: false。
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(&json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}));
    let (tr, _) = parser.push(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","is_error":"true","content":"fail"}]}}));
    assert!(matches!(
        tr.as_slice(),
        [DriverEvent::ToolFinished { ok: false, .. }]
    ));

    // V50-078：[1M] 大小写不匹配时不得回退字典序更靠前的 200K 项。
    let msg = json!({
        "modelUsage": {
            "claude-sonnet-4-5": { "contextWindow": 200_000 },
            "claude-sonnet-4-5[1m]": { "contextWindow": 1_000_000 }
        }
    });
    assert_eq!(
        parse_context_window(&msg, Some("claude-sonnet-4-5[1M]"), Some("sonnet")),
        Some(1_000_000)
    );

    assert_eq!(
        parse_context_window(&msg, Some("claude-sonnet-4-5"), None),
        None
    );
    assert_eq!(
        parse_context_window(&msg, Some("claude-sonnet-4-5"), Some("sonnet")),
        Some(200_000)
    );
    // V50-079：无 spend 仅 monthly_limit=0 时才报零消费上限；有有效 spend 时不得矛盾。
    let (b_zero, _) = parse_get_usage_response(&json!({
        "rate_limits": { "extra_usage": { "is_enabled": true, "monthly_limit": 0 } }
    }));
    assert_eq!(b_zero[0].remaining_percent, Some(0));
    assert_eq!(b_zero[0].detail.as_deref(), Some("已达零消费上限"));
}

#[test]
fn v50_648_081_651_652_653_654_988_quota_and_probe_edges() {
    // V50-648：仅返回已过期桶时不得覆盖旧有效额度缓存。
    let qcache = ClaudeQuotaCache::default();
    let icache = ClaudeInitCache::default();
    let future = now_epoch_ms() + 60_000;
    let past = now_epoch_ms() - 60_000;
    qcache.replace_usage(
        None,
        vec![quota_bucket(
            "five_hour",
            "global",
            Some(300),
            "5 小时",
            Some(80),
            Some(future),
            None,
        )],
    );
    let mut snap = ProbeSnapshot {
        version: None,
        models: Vec::new(),
        suffix_1m_map: Default::default(),
        account: None,
        usage_buckets: vec![quota_bucket(
            "five_hour",
            "global",
            Some(300),
            "5 小时",
            Some(10),
            Some(past),
            None,
        )],
        overage_name: None,
        usage_ok: true,
        usage_confirmed_unavailable: false,
    };
    assert!(!apply_probe_snapshot(&qcache, &icache, &mut snap));
    let (kept, _) = qcache.snapshot_with_timestamp(true);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].remaining_percent, Some(80));

    // V50-081：Ratio 模式 1e308 溢出 inf 时丢弃而非返回 remaining_percent: Some(0)。
    let overflow = parse_claude_rate_limits_with_overage(
        &json!({"rate_limit_info":{"rateLimitType":"five_hour","utilization":1e308}}),
        None,
    );
    assert!(overflow.is_empty());

    // V50-651 & V50-652：跳过非布尔 loggedIn 前置日志对象，大小写不敏感匹配 OAUTH_TOKEN。
    let auth = parse_auth_status(
        "{\"loggedIn\":\"checking\"}\n{\"loggedIn\":true,\"authMethod\":\"OAUTH_TOKEN\"}",
    )
    .expect("parse auth");
    assert!(auth.logged_in);
    assert_eq!(auth.plan_label.as_deref(), Some("Claude 订阅"));

    // V50-653：非 ASCII model_scoped 桶名不碰撞。
    let (id_a, scope_a) = scoped_seven_day_bucket_meta("模型甲");
    let (id_b, scope_b) = scoped_seven_day_bucket_meta("模型乙");
    assert_ne!(id_a, id_b);
    assert_ne!(scope_a, scope_b);

    // V50-654：efforts 去重且默认 "high" 忽略大小写。
    let (models, _) = parse_initialize_models_with_1m_map(&json!({
        "models":[{"value":"m1","displayName":"M1","supportedEffortLevels":["low","HIGH","high","low"]}]
    }));
    assert_eq!(models[0].efforts, vec!["low", "HIGH"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("HIGH"));

    // V50-988：空模型探测与账号切换均清空 suffix_1m_support。
    icache.record_model_1m_map([("custom-gw".to_owned(), true)].into_iter().collect());
    assert!(icache.supports_1m_suffix("custom-gw"));
    icache.record_model_1m_map(Default::default());
    assert!(!icache.supports_1m_suffix("custom-gw"));
    icache.record_model_1m_map([("custom-gw".to_owned(), true)].into_iter().collect());
    icache.record_session_init(&json!({"account":{"email":"a@x.com"},"models":[]}));
    assert!(!icache.supports_1m_suffix("custom-gw"));
}

#[tokio::test]
async fn context_window_uses_applied_tier_during_turn() {
    use crate::claude::conn::{ClaudeState, tests::spawn_activated_pump};
    use crate::claude::session::ClaudeSession;
    use crate::test_support::{duplex_ndjson, recv_event};
    use crate::traits::{DriverSession, TurnInput};
    let (state, mut events) = ClaudeState::for_test(mesh_protocol::PermissionMode::Auto, None);
    let (ch, inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(ch.clone()).await;
    spawn_activated_pump(&state, &ch, inbound);
    let session = ClaudeSession::from_state(state);
    let (res, ()) = tokio::join!(
        session.set_model("sonnet", None, false, false, Some("1m")),
        async {
            let req = peer.recv().await;
            assert_eq!(req["request"]["model"], "sonnet[1m]");
            peer.send(&json!({"type":"control_response","response":{"subtype":"success","request_id":req["request_id"]}})).await;
        }
    );
    res.expect("切到 1M");
    session
        .send_turn(TurnInput::text("继续"))
        .await
        .expect("发送");
    assert_eq!(peer.recv().await["type"], "user");
    session
        .set_model("sonnet", None, false, false, Some("200k"))
        .await
        .expect("下一轮改回普通档");
    peer.send(&json!({"type":"stream_event","event":{"type":"message_start","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":250000}}}})).await;
    peer.send(&json!({"type":"result","subtype":"success","modelUsage":{"claude-sonnet-4-5":{"contextWindow":200000},"claude-sonnet-4-5[1M]":{"contextWindow":1000000},"haiku":{"contextWindow":200000}}})).await;
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ContextUpdated { limit: None, .. }
    ));
    let window = recv_event(&mut events).await;
    assert!(
        matches!(
            window,
            DriverEvent::ContextUpdated {
                used: 250000,
                limit: Some(1000000)
            }
        ),
        "{window:?}"
    );
}

#[tokio::test]
async fn old_session_cannot_restore_previous_account_limits() {
    use crate::claude::conn::{ClaudeState, tests::spawn_activated_pump};
    use crate::test_support::{duplex_ndjson, recv_event};
    let (state, mut events) = ClaudeState::for_test(mesh_protocol::PermissionMode::Auto, None);
    let (ch, inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(ch.clone()).await;
    state
        .init_cache
        .record_session_init(&json!({"account":{"workspaceId":"a"}}));
    spawn_activated_pump(&state, &ch, inbound);
    for id in ["old", "new"] {
        peer.send(&json!({"rate_limit_info":{"rateLimitType":"five_hour","utilization":0.99}}))
            .await;
        peer.send(&json!({"type":"system","subtype":"init","session_id":id}))
            .await;
        assert!(matches!(
            recv_event(&mut events).await,
            DriverEvent::ExternalId { .. }
        ));
        let buckets = state.quota_cache.snapshot_with_timestamp(true).0;
        if id == "old" {
            assert_eq!(buckets.len(), 1);
            assert!(
                state
                    .init_cache
                    .record_session_init(&json!({"account":{"workspaceId":"b"}}))
            );
            state.quota_cache.clear();
        } else {
            assert!(buckets.is_empty());
        }
    }
}
