//! ACP 同步提问专项单测：`session/elicitation` 自然序 `q1..q10` + `qN_other` 折叠、`interaction_*` 路由与回包。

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

    let answer = "1. Alpha\n2. OptA、custom note\n3. typed custom\n4. Beta、extra\n5.";
    let reply = parsed.encode_response(answer);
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
    let omitted = "1. Alpha\n2. OptA、custom note\n3. typed custom\n4. Beta、extra";
    assert_eq!(parsed.encode_response(omitted), reply);
    assert_eq!(
        parsed.encode_response(""),
        json!({ "action": { "action": "cancel" } })
    );

    let flat = parse_elicitation_request(&params, ElicitationEnvelope::Flat).expect("flat");
    assert_eq!(flat.encode_response(""), json!({ "action": "cancel" }));
}

#[test]
fn elicitation_treats_unselected_placeholder_as_unanswered() {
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

    // 跳过可选题时前端回传 `"未选"`，不得写入文本字段或 `*_other` 字段。
    let skipped = parsed.encode_response("1. Alpha\n2. 未选\n3. 未选\n4. 未选");
    assert_eq!(
        skipped,
        json!({ "action": "accept", "content": { "q1": "a" } })
    );

    // 必填题为 `"未选"` 时视为未作答并取消。
    let missing_required = parsed.encode_response("1. 未选\n2. note\n3. One\n4. OptX");
    assert_eq!(missing_required, json!({ "action": "cancel" }));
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
        .respond_question(&qid, "Safe")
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
    session
        .respond_question(&qid2, "Verified")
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

    let parsed_inter = parse_interaction_question(&req["params"]).expect("inter");
    assert_eq!(
        encode_interaction_outcome(&parsed_inter.options, " opt:1 "),
        json!({ "outcome": { "outcome": "selected", "optionId": " opt:1 " } })
    );
    assert_eq!(
        encode_interaction_outcome(&parsed_inter.options, "  "),
        json!({ "outcome": { "outcome": "cancelled" } })
    );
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

    // 2) items.oneOf 多选支持选项文案自带 '、'（最长前缀贪心匹配），并支持 boolean / integer / number。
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

    let reply =
        parsed.encode_response("1. 苹果、香蕉与梨、葡萄、自定义火龙果\n2. 是\n3. 16\n4. 0.75");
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

    // 整数题填入小数或非法文本时返回 cancel，不发送违反 schema 的字符串。
    assert_eq!(
        parsed.encode_response("1. 苹果\n2. 否\n3. 1.5\n4. 0.5"),
        json!({ "action": "cancel" })
    );
}
