//! ACP 同步提问专项单测：`session/elicitation` 自然序 `q1..q10` + `qN_other` 折叠、`interaction_*` 路由与回包。

use crate::question::answer;
use std::sync::Arc;

use mesh_protocol::PermissionMode;
use serde_json::json;

use crate::acp::elicitation::{
    ElicitationEnvelope, encode_interaction_outcome, is_interaction_permission,
    parse_elicitation_request, parse_interaction_question,
};
use crate::acp::map::client_capabilities;
use crate::acp::prompt::ActivePrompt;
use crate::acp::upgrade_tests::setup_pair;
use crate::test_support::recv_event;
use crate::traits::{DriverEvent, DriverSession};

#[test]
fn elicitation_sorts_q1_to_q10_naturally_and_folds_other_fields() {
    let mut props = serde_json::Map::new();
    for key in ["q1", "q10", "q2", "q3", "q9"] {
        props.insert(
            key.into(),
            json!({
                "type": "string",
                "title": format!("Question {key}"),
                "oneOf": [
                    { "const": "1", "title": "Alpha" },
                    { "const": "2", "title": "Beta" }
                ]
            }),
        );
        props.insert(
            format!("{key}_other"),
            json!({ "type": "string", "title": "Other" }),
        );
    }
    props.insert(
        "q2".into(),
        json!({
            "type": "array",
            "title": "Question q2",
            "items": {
                "anyOf": [
                    { "const": "1", "title": "OptA" },
                    { "const": "2", "title": "OptB" }
                ]
            }
        }),
    );

    let params = json!({
        "sessionId": "sid-1",
        "mode": "form",
        "message": "5 questions",
        "requestedSchema": {
            "type": "object",
            "properties": serde_json::Value::Object(props),
            "required": ["q1"]
        }
    });
    let parsed = parse_elicitation_request(&params, ElicitationEnvelope::LegacyNested)
        .expect("parsed elicitation");
    let ids: Vec<&str> = parsed.items.iter().map(|it| it.id.as_str()).collect();
    assert_eq!(ids, vec!["q1", "q2", "q3", "q9", "q10"]);
    assert!(parsed.items[1].multi_select);

    let answers = [
        answer("q1", &["1"], ""),
        answer("q2", &["1"], "custom note"),
        answer("q3", &[], "typed custom"),
        answer("q9", &["2"], "extra"),
        answer("q10", &[], ""),
    ];
    let reply = parsed.encode_response(&answers).expect("reply");
    assert_eq!(
        reply,
        json!({
            "action": {
                "action": "accept",
                "content": {
                    "q1": "1",
                    "q2": ["1"],
                    "q2_other": "custom note",
                    "q3_other": "typed custom",
                    "q9": "2",
                    "q9_other": "extra"
                }
            }
        })
    );
    // 省略可选第 5 题行同样视作跳过，不得把整段回答误填进第 5 题。
    assert_eq!(
        parsed.encode_response(&answers[..4]).expect("omitted"),
        reply
    );
    assert!(parsed.encode_response(&[]).is_err());
    let flat = parse_elicitation_request(&params, ElicitationEnvelope::Flat).expect("flat");
    assert!(flat.encode_response(&[]).is_err());
}

#[test]
fn elicitation_skips_optional_and_preserves_literal_text() {
    let params = json!({
        "sessionId": "sid-2",
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q1": {
                    "type": "string",
                    "title": "Required choice",
                    "oneOf": [{ "const": "a", "title": "Alpha" }]
                },
                "q2": { "type": "string", "title": "Optional text" },
                "q3": {
                    "type": "string",
                    "title": "Optional single",
                    "oneOf": [{ "const": "1", "title": "One" }]
                },
                "q3_other": { "type": "string", "title": "Other" },
                "q4": {
                    "type": "array",
                    "title": "Optional multi",
                    "items": { "anyOf": [{ "const": "x", "title": "OptX" }] }
                },
                "q4_other": { "type": "string", "title": "Other" }
            },
            "required": ["q1"]
        }
    });
    let parsed =
        parse_elicitation_request(&params, ElicitationEnvelope::Flat).expect("parsed elicitation");

    assert!(parsed.items[0].required && !parsed.items[0].allow_text);
    assert_eq!(
        parsed
            .encode_response(&[answer("q1", &["a"], ""), answer("q2", &[], "未选")])
            .expect("reply"),
        json!({"action":"accept","content":{"q1":"a","q2":"未选"}})
    );
    assert!(
        parsed
            .encode_response(&[answer("q2", &[], "note")])
            .is_err()
    );
}

#[tokio::test]
async fn elicitation_and_interaction_roundtrip_via_respond_question() {
    let caps = client_capabilities();
    assert_eq!(caps.pointer("/elicitation/form"), Some(&json!({})));
    assert!(caps.pointer("/fs/writeTextFile").is_none());

    // 1. session/elicitation 端到端回包
    let (session, state, mut rx, mut peer, rpc) = setup_pair(PermissionMode::Auto, false).await;
    let _ = state.flags.try_begin_turn().expect("begin");
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&rpc),
        "sid-1".into(),
        state.events.clone(),
    ));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": 41,
        "method": "session/elicitation",
        "params": {
            "sessionId": "sid-1",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Pick mode",
                        "oneOf": [{ "const": "1", "title": "Fast" }, { "const": "2", "title": "Safe" }]
                    },
                    "q1_other": { "type": "string", "title": "Other" }
                }
            }
        }
    }))
    .await;
    let qid = match recv_event(&mut rx).await {
        DriverEvent::QuestionRequested {
            question_id,
            items,
            deferred,
        } => {
            assert!(!deferred);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].prompt, "Pick mode");
            question_id
        }
        other => panic!("expected QuestionRequested, got {other:?}"),
    };
    session
        .respond_question(&qid, &[answer("q1", &["2"], "")])
        .await
        .expect("respond elicitation");
    let reply = peer.recv().await;
    assert_eq!(
        reply,
        json!({
            "jsonrpc": "2.0",
            "id": 41,
            "result": { "action": { "action": "accept", "content": { "q1": "2" } } }
        })
    );

    // 2. Auto 模式下 interaction_* 仍路由为提问，绝不自动放行或转审批卡
    let req = json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "session/request_permission",
        "params": {
            "sessionId": "sid-1",
            "toolCall": {
                "toolCallId": "interaction_abc123",
                "title": "Which label?"
            },
            "options": [
                { "optionId": " opt:1 ", "name": "Verified", "kind": "allow_once" },
                { "optionId": "2", "name": "Rejected", "kind": "reject_once" }
            ]
        }
    });
    assert!(is_interaction_permission(&req["params"]));
    peer.send(&req).await;
    let qid2 = match recv_event(&mut rx).await {
        DriverEvent::QuestionRequested {
            question_id,
            items,
            deferred,
        } => {
            assert!(!deferred);
            assert_eq!(items[0].prompt, "Which label?");
            question_id
        }
        other => panic!("expected interaction QuestionRequested, got {other:?}"),
    };
    assert!(
        session
            .respond_question(&qid2, &[answer("interaction_abc123", &[], "绿色")])
            .await
            .is_err()
    );
    session
        .respond_question(&qid2, &[answer("interaction_abc123", &[" opt:1 "], "")])
        .await
        .expect("respond interaction");
    let reply2 = peer.recv().await;
    assert_eq!(
        reply2,
        json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": { "outcome": { "outcome": "selected", "optionId": " opt:1 " } }
        })
    );

    let item = parse_interaction_question(&req["params"]).expect("item");
    assert!(!item.allow_text);
    assert!(encode_interaction_outcome(&item, &[]).is_err());
}

#[test]
fn elicitation_supports_pause_mark_in_labels_boolean_number_items_oneof_and_rejects_unknown_required()
 {
    // 1) 含未知类型必填字段的表单必须拒绝解析（返回 None 交由上层直接回复 cancel）。
    let unknown_req = json!({
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q1": { "type": "string", "title": "Name" },
                "unsupported": { "type": "object", "title": "Nested" }
            },
            "required": ["unsupported"]
        }
    });
    assert!(
        parse_elicitation_request(&unknown_req, ElicitationEnvelope::Flat).is_none(),
        "含无法解析的必填字段必须直接取消"
    );

    // 2) items.oneOf 多选支持选项文案自带 '、'，并支持 boolean / integer / number。
    let schema = json!({
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q1": {
                    "type": "array",
                    "title": "选择水果组合",
                    "items": {
                        "oneOf": [
                            { "const": "combo", "title": "苹果、香蕉与梨" },
                            { "const": "apple", "title": "苹果" },
                            { "const": "grape", "title": "葡萄" }
                        ]
                    }
                },
                "q1_other": { "type": "string", "title": "其他" },
                "q2": { "type": "boolean", "title": "是否开启缓存" },
                "q3": { "type": "integer", "title": "并发数" },
                "q4": { "type": "number", "title": "采样温度" }
            },
            "required": ["q1", "q2", "q3", "q4"]
        }
    });
    let parsed = parse_elicitation_request(&schema, ElicitationEnvelope::Flat).expect("parsed");
    assert_eq!(parsed.items.len(), 4);
    assert_eq!(parsed.items[1].options.len(), 2);

    let mut values = [
        answer("q1", &["combo", "grape"], "自定义火龙果"),
        answer("q2", &["true"], ""),
        answer("q3", &[], "16"),
        answer("q4", &[], "0.75"),
    ];
    let reply = parsed.encode_response(&values).expect("reply");
    assert_eq!(
        reply,
        json!({
            "action": "accept",
            "content": {
                "q1": ["combo", "grape"],
                "q1_other": "自定义火龙果",
                "q2": true,
                "q3": 16,
                "q4": 0.75
            }
        })
    );

    values[2].text = "1.5".into();
    assert!(parsed.encode_response(&values).is_err());
}

#[tokio::test]
async fn elicitation_anyof_other_and_padded_const_and_prompt_acc_edge_cases() {
    // 1) anyOf 伴生 *_other 字段不得被折叠为自由文本；带首尾空白的 const 值保持原样。
    let params = json!({
        "mode": "form",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q1": {
                    "type": "string",
                    "title": "Main",
                    "oneOf": [{ "const": " opt-a ", "title": "Choice A" }]
                },
                "q1_other": {
                    "type": "string",
                    "title": "Other",
                    "anyOf": [{ "const": "sub1", "title": "Sub 1" }]
                }
            },
            "required": ["q1", "q1_other"]
        }
    });
    let parsed = parse_elicitation_request(&params, ElicitationEnvelope::Flat).expect("parsed");
    assert_eq!(parsed.items.len(), 2, "带 anyOf 的 *_other 不得被错误折叠");
    assert_eq!(
        parsed
            .encode_response(&[
                answer("q1", &[" opt-a "], ""),
                answer("q1_other", &["sub1"], "")
            ])
            .expect("reply"),
        json!({ "action": "accept", "content": { "q1": " opt-a ", "q1_other": "sub1" } })
    );

    // 2) ActivePrompt: 非文本 content 不吞掉 text_chunks，name/_meta 跨 update 保留，tool_call_update 识别 ask_question。
    let (rpc, _in, _peer) = crate::test_support::duplex_rpc(2048);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "sid-acc".into(), tx);
    prompt
        .update(&json!({
            "sessionId": "sid-acc",
            "update": {
                "sessionUpdate": "tool_call_content_chunk",
                "toolCallId": "t1",
                "content": { "type": "text", "text": "streamed log" }
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "sid-acc",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "status": "in_progress",
                "name": "other",
                "_meta": { "toolName": "my_custom_tool" },
                "content": [{ "type": "terminal", "terminalId": "term-1" }]
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "sid-acc",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "status": "completed"
            }
        }))
        .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolStarted { call_id, name, .. }) if call_id == "t1" && name == "my_custom_tool"
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, output_summary, .. }) if call_id == "t1" && output_summary == "streamed log"
    ));

    // tool_call_update 增量补齐 ask_question 信息时同样登记为待提问并在 finish() 发出。
    prompt
        .update(&json!({
            "sessionId": "sid-acc",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "ask-u1",
                "status": "in_progress",
                "title": "ask_question",
                "rawInput": { "questions": [{ "question": "继续吗？", "options": ["是", "否"] }] }
            }
        }))
        .await;
    prompt.finish();
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::QuestionRequested { deferred: true, items, .. })
            if items.len() == 1 && items[0].prompt == "继续吗？"
    ));
}

#[tokio::test]
async fn stale_set_model_cannot_overwrite_newer_target_and_abnormal_stop_skips_prompt_finish() {
    use crate::acp::conn::DesiredModel;
    use crate::acp::session::AcpSession;
    use crate::traits::TurnInput;

    // 1) 空闲态旧 set_model 挂起期间，活跃轮内发起更新的 set_model；旧切换完成后不得覆写新目标。
    let (session, state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Auto, false).await;
    let slow_set = tokio::spawn({
        let st = Arc::clone(&state);
        async move {
            AcpSession::from_state_for_test(st)
                .set_model("stale-model", Some("low"), false, false, None)
                .await
        }
    });
    let req = peer.recv().await;
    assert_eq!(req["method"], "session/set_model");
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    session
        .set_model("fresh-model", Some("high"), false, false, None)
        .await
        .expect("活跃轮快速更新目标");
    peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
        .await;
    slow_set.await.expect("join").expect("slow_set ok");
    assert_eq!(
        *state.desired_model.lock().await,
        DesiredModel {
            model: "fresh-model".into(),
            effort: Some("high".into()),
        }
    );
    assert_eq!(state.flags.finish_turn(turn_gen), Some(false));

    // 2) 下一轮自动按新目标 fresh-model-high 同步，且非 end_turn（max_tokens）不触发异步提问。
    session
        .send_turn(TurnInput::text("ask"))
        .await
        .expect("send_turn");
    let resync_req = peer.recv().await;
    assert_eq!(resync_req["method"], "session/set_model");
    assert_eq!(resync_req["params"]["modelId"], "fresh-model-high");
    peer.send(&json!({ "jsonrpc": "2.0", "id": resync_req["id"], "result": {} }))
        .await;
    let prompt_req = peer.recv().await;
    assert_eq!(prompt_req["method"], "session/prompt");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sid-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "ask-1",
                "title": "ask_question",
                "rawInput": { "questions": [{ "question": "选哪项？", "options": ["A", "B"] }] }
            }
        }
    }))
    .await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": prompt_req["id"],
        "result": { "stopReason": "max_tokens" }
    }))
    .await;
    loop {
        match recv_event(&mut rx).await {
            DriverEvent::QuestionRequested { .. } => {
                panic!("非 end_turn 失败回合不得触发异步提问");
            }
            DriverEvent::TurnFinished { ok: false, .. } => break,
            _ => {}
        }
    }
}
