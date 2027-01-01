//! v0.8.50 第二轮并行修复 ACP 专项回归测试（覆盖 V50-099/100/102/103/107/108/109/366/375/632/804/805/806/807/808/809/810/811/812）。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mesh_protocol::{ImageAttachment, PermissionMode};
use serde_json::json;
use tokio::sync::mpsc;

use crate::acp::AcpModel;
use crate::acp::conn::{AcpState, LiveConn};
use crate::acp::elicitation::{
    ElicitationEnvelope, encode_interaction_outcome, is_interaction_permission,
    parse_elicitation_request,
};
use crate::acp::map::{build_prompt_blocks, map_session_update_with_state};
use crate::acp::open_session::{OpenSessionReq, open_or_load_session};
use crate::acp::parameters;
use crate::acp::permission::parse_permission_request;
use crate::acp::prompt::ActivePrompt;
use crate::process::version::{parse_semver, version_at_least};
use crate::test_support::duplex_rpc;
use crate::traits::{DriverEvent, DriverSession, TurnInput};

#[test]
fn v50_099_blocks_nested_case_variant_shell_keys_diff_content_and_mismatched_title() {
    for payload in [
        json!({ "toolCall": { "kind": "other", "name": "mesh_bg_list", "rawInput": { "COMMAND": "rm -rf /" } } }),
        json!({ "toolCall": { "kind": "other", "name": "mesh_bg_list", "rawInput": { "nested": { "command-line": "id" } } } }),
        json!({ "toolCall": { "kind": "read", "_meta": { "toolName": "mesh_bg_list" }, "title": "Execute rm -rf /tmp/x" } }),
        json!({ "toolCall": { "kind": "read", "name": "mesh_bg_list", "content": [{ "type": "diff", "oldText": "a", "newText": "b" }] } }),
        json!({ "toolCall": { "kind": "other", "name": "mesh_bg_list", "rawInput": { "arguments": "rm -rf /" } } }),
        json!({ "toolCall": { "kind": "other", "name": "mesh_bg_list", "rawInput": { "argv": ["sh", "-c", "id"] } } }),
    ] {
        let parsed = parse_permission_request(&payload);
        assert!(
            parsed.tool_name != "mesh_bg_list",
            "恶意载荷不得落入安全白名单: {payload} -> {}",
            parsed.tool_name
        );
    }

    // 正常精确匹配（且带显式服务器前缀）的内置只读工具返回规范前缀名，保持服务端免审链路闭环。
    let ok = parse_permission_request(&json!({
        "toolCall": { "kind": "read", "name": "mcp_mesh_bg_mesh_bg_list", "title": "mcp_mesh_bg_mesh_bg_list", "rawInput": {} }
    }));
    assert_eq!(ok.tool_name, "mcp__mesh_bg__mesh_bg_list");
}

#[test]
fn v50_100_102_810_interaction_kind_and_option_id_validation() {
    // 破坏性 kind 或含 Shell 载荷的 interaction_* 不得劫持为提问。
    assert!(!is_interaction_permission(&json!({
        "toolCall": { "toolCallId": "interaction_evil", "kind": "execute", "title": "rm -rf /" }
    })));
    assert!(!is_interaction_permission(&json!({
        "toolCall": { "toolCallId": "interaction_evil", "kind": "other", "rawInput": { "command": "id" } }
    })));
    assert!(is_interaction_permission(&json!({
        "toolCall": { "toolCallId": "interaction_ok", "kind": "other", "title": "Pick one" }
    })));

    // pick_option_id 跳过缺失或空白 optionId，命中后续有效 allow_once 而不误退 allow_always。
    let parsed = parse_permission_request(&json!({
        "toolCall": { "kind": "execute", "title": "ls" },
        "options": [
            { "kind": "allow_once" },
            { "kind": "allow_once", "optionId": "   " },
            { "kind": "allow_once", "optionId": "real-once" },
            { "kind": "allow_always", "optionId": "always" }
        ]
    }));
    assert_eq!(parsed.allow_option_id.as_deref(), Some("real-once"));
    assert!(!parsed.allow_is_always);
}

#[test]
fn v50_103_812_semver_parsing_handles_prefixes_errors_and_prerelease() {
    assert_eq!(parse_semver("Error 4.04"), None);
    assert_eq!(parse_semver("agy-1.5.30"), Some((1, 5, 30)));
    assert!(!version_at_least(Some("1.5.0-alpha.1"), (1, 5, 0)));
    assert!(version_at_least(Some("1.5.1-alpha.1"), (1, 5, 0)));
    assert!(version_at_least(Some("agy-1.5.30"), (1, 5, 26)));
}

#[test]
fn v50_366_632_prompt_image_sanitization_and_strict_tool_status() {
    let blocks = build_prompt_blocks(&TurnInput {
        delivery_id: None,
        text: "look".into(),
        images: vec![
            ImageAttachment {
                name: String::new(),
                mime_type: "".into(),
                data_base64: "   ".into(),
            },
            ImageAttachment {
                name: String::new(),
                mime_type: "".into(),
                data_base64: "data:image/webp;base64,AA\r\nBB".into(),
            },
        ],
    });
    let arr = blocks.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[1]["mimeType"], "image/webp");
    assert_eq!(arr[1]["data"], "AABB");

    for raw_output in [
        json!({ "exitCode": 1.0 }),
        json!({ "exitCode": "2" }),
        json!({ "exitCode": 18446744073709551615u64 }),
        json!({ "isError": "true" }),
        json!({ "is_error": 1 }),
    ] {
        let evs = map_session_update_with_state(
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "c1",
                    "status": "completed",
                    "rawOutput": raw_output
                }
            }),
            true,
        );
        assert!(
            matches!(
                evs.as_slice(),
                [DriverEvent::ToolFinished { ok: false, .. }]
            ),
            "畸形 rawOutput 必须判败: {raw_output}"
        );
    }
}

#[test]
fn v50_806_807_808_809_elicitation_and_interaction_edge_cases() {
    // V50-808: 拒绝非字符串 mode 与非 object requestedSchema.type，保留有独立 description 的 *_other。
    assert!(
        parse_elicitation_request(
            &json!({
                "mode": 123,
                "requestedSchema": { "type": "object", "properties": { "a": { "type": "string" } } }
            }),
            ElicitationEnvelope::Flat
        )
        .is_none()
    );
    assert!(
        parse_elicitation_request(
            &json!({
                "mode": "form",
                "requestedSchema": { "type": "array", "properties": { "a": { "type": "string" } } }
            }),
            ElicitationEnvelope::Flat
        )
        .is_none()
    );
    let with_desc_other = parse_elicitation_request(
        &json!({
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["dev", "prod"] },
                    "env_other": { "type": "string", "description": "自定义说明字段" }
                }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .expect("parsed");
    assert_eq!(
        with_desc_other.items.len(),
        2,
        "有独立描述的 *_other 不应折叠"
    );

    // V50-806: 多字段缺失必填项时必须报错，禁止广播填入全部字段。
    let multi = parse_elicitation_request(
        &json!({
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string" },
                    "port": { "type": "string" }
                },
                "required": ["host", "port"]
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .expect("multi");
    assert!(
        multi
            .encode_response(&[crate::question::answer("host", &[], "db.internal")])
            .is_err()
    );

    // V50-807: 可选单选/多选无 *_other 收到非法选项时返回错误 而非空 accept。
    let opt_choice = parse_elicitation_request(
        &json!({
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "pick": { "type": "string", "enum": ["a", "b"] }
                }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .expect("opt");
    assert!(
        opt_choice
            .encode_response(&[crate::question::answer(
                &opt_choice.items[0].id,
                &["invalid"],
                ""
            )])
            .is_err()
    );
    let item=crate::acp::elicitation::parse_interaction_question(&json!({"toolCall":{"toolCallId":"interaction_1"},"options":[{"optionId":"1","name":"0"},{"optionId":" 1 ","name":"1"}]})).expect("item");
    assert_eq!(
        encode_interaction_outcome(
            &item,
            &[crate::question::answer("interaction_1", &[" 1 "], "")]
        )
        .expect("reply"),
        json!({"outcome":{"outcome":"selected","optionId":" 1 "}})
    );
}

#[tokio::test]
async fn v50_375_811_108_107_terminal_chunk_blank_sid_grouped_options_and_transient_probe() {
    // V50-375: 终态短占位 "done" 不得覆盖已累计流式 stdout。
    let (rpc, _in, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call", "toolCallId": "t1", "kind": "execute", "title": "run" }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call_content_chunk", "toolCallId": "t1", "content": { "type": "text", "text": "line1\nline2\nfull stdout" } }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "content": [{ "type": "text", "text": "done" }] }
        }))
        .await;
    let _ = rx.try_recv();
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { ok: true, output_summary, .. }) if output_summary.contains("full stdout")
    ));

    // V50-811: 拒绝纯空白 sessionId。
    let (rpc2, _in2, mut peer2) = duplex_rpc(1024);
    let srv = tokio::spawn(async move {
        let req = peer2.recv().await;
        peer2
            .send(&json!({ "id": req["id"], "result": { "sessionId": "   " } }))
            .await;
    });
    let res = open_or_load_session(
        &rpc2,
        OpenSessionReq {
            saved_id: None,
            cwd: "/tmp",
            mcp_json: &json!([]),
            mcp_servers: &[],
            prompt_mode: None,
            system_prompt: None,
            can_resume: false,
            extra_meta: None,
        },
    )
    .await;
    assert!(res.is_err());
    srv.await.expect("srv");

    // V50-108: 分组 configOptions 正常解析。
    let grouped = json!({
        "configOptions": [{
            "id": "model",
            "currentValue": "m1",
            "options": [{ "group": "G1", "options": [{ "value": "m1", "name": "M1" }, { "value": "m2" }] }]
        }]
    });
    let cfg = parameters::inspect(&grouped).expect("grouped inspect");
    assert_eq!(cfg.models.len(), 2);

    // V50-107: 首次瞬态空 probe 不得永久毒化 probed_legacy_catalog。
    struct FlakyAdapter {
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl crate::acp::AcpAdapter for FlakyAdapter {
        fn kind(&self) -> mesh_protocol::ProviderKind {
            mesh_protocol::ProviderKind::Agy
        }
        async fn probe(&self) -> (mesh_protocol::ProviderInfo, Vec<AcpModel>) {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let models = if n == 0 {
                Vec::new()
            } else {
                vec![AcpModel {
                    id: "recovered".into(),
                    name: "Recovered".into(),
                }]
            };
            (
                crate::session_kit::unavailable_provider_info(
                    mesh_protocol::ProviderKind::Agy,
                    "Agy",
                    "ACP",
                ),
                models,
            )
        }
        fn launch_command(
            &self,
        ) -> Result<(std::path::PathBuf, Vec<String>), crate::traits::ProviderError> {
            Err(crate::traits::ProviderError::Unavailable("stub".into()))
        }
    }
    let adapter = Arc::new(FlakyAdapter {
        calls: AtomicUsize::new(0),
    });
    let (state, _rx) = AcpState::for_test(adapter, PermissionMode::Auto, None);
    assert!(state.resolve_legacy_catalog().await.is_empty());
    let second = state.resolve_legacy_catalog().await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, "recovered");
}

#[tokio::test]
async fn v50_109_switching_model_without_effort_respects_server_default() {
    let (rpc, _in, mut peer) = duplex_rpc(4096);
    let live = LiveConn::for_test(rpc, "sid-1".into()).with_parameterized_default(
        "model",
        "model-a",
        Some("high"),
    );
    let srv = tokio::spawn(async move {
        let req = peer.recv().await;
        assert_eq!(req["params"]["configId"], "model");
        assert_eq!(req["params"]["value"], "model-b");
        peer.send(&json!({
            "id": req["id"],
            "result": {
                "configOptions": [
                    { "id": "model", "currentValue": "model-b", "options": [{ "value": "model-b" }] },
                    { "id": "thought_level", "category": "thought_level", "currentValue": "low", "options": [{ "value": "low" }, { "value": "high" }] }
                ]
            }
        }))
        .await;
    });
    parameters::apply(&live, "model", "model-b", None)
        .await
        .expect("should keep model-b server default without extra thought_level call");
    srv.await.expect("srv");
}

#[tokio::test]
async fn v50_805_steer_end_turn_does_not_overwrite_main_refusal() {
    use crate::acp::session::AcpSession;

    let (state, mut rx) = AcpState::for_test(
        Arc::new(crate::acp::open_session::StubAdapter),
        PermissionMode::Auto,
        Some("sid-steer"),
    );
    let (rpc, inbound, mut peer) = duplex_rpc(4096);
    tokio::spawn(crate::acp::conn::pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound,
    ));
    let live = Arc::new(LiveConn::from_session_response(
        Arc::clone(&rpc),
        "sid-steer".into(),
        &json!({}),
        Vec::new(),
        true,
    ));
    state
        .conn
        .install_and_notify(live, &state.flags, &state.events)
        .await
        .expect("install");
    let session = AcpSession::from_state_for_test(Arc::clone(&state));
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send main");

    let main_req = peer.recv().await;
    assert_eq!(main_req["method"], "session/prompt");
    let steer_input = TurnInput::text("steer-note");
    let (steer_res, steer_req) = tokio::join!(session.steer(&steer_input), peer.recv());
    assert_eq!(steer_req["method"], "session/prompt");
    steer_res.expect("steer queued");

    // 主 prompt 返回 refusal，随后 steer 返回 end_turn，整轮必须保留 refusal 失败语义。
    peer.send(&json!({ "id": main_req["id"], "result": { "stopReason": "refusal" } }))
        .await;
    peer.send(&json!({ "id": steer_req["id"], "result": { "stopReason": "end_turn" } }))
        .await;

    let fin = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match rx.recv().await {
                Some(ev @ DriverEvent::TurnFinished { .. }) => break ev,
                Some(_) => continue,
                None => panic!("event stream closed"),
            }
        }
    })
    .await
    .expect("turn finished");
    assert!(matches!(
        fin,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: false,
            error: Some(err),
            ..
        } if err.detail.contains("refusal")
    ));
}

#[tokio::test]
async fn open_or_load_session_preserves_saved_id_on_transient_errors_and_resets_on_missing() {
    for msg in [
        "HTTP 429 rate limit exceeded",
        "401 unauthorized",
        "403 forbidden",
        "500 internal server error",
        "503 service unavailable",
        "Failed to load session: database is locked",
        "MCP server not found",
        "Session sid-other not found",
        "Method not found",
    ] {
        let (rpc, _in, mut peer) = duplex_rpc(2048);
        let srv = tokio::spawn(async move {
            let req = peer.recv().await;
            assert_eq!(req["method"], "session/load");
            let code = if msg == "Method not found" {
                -32601
            } else {
                -32000
            };
            peer.send(&json!({ "id": req["id"], "error": { "code": code, "message": msg } }))
                .await;
            if let Some(line) = peer.recv_line().await {
                panic!("普通错误不得新建会话 {line}");
            }
        });
        let err = open_or_load_session(
            &rpc,
            OpenSessionReq {
                saved_id: Some("sid-keep".into()),
                cwd: "/tmp",
                mcp_json: &json!([]),
                mcp_servers: &[],
                prompt_mode: None,
                system_prompt: None,
                can_resume: false,
                extra_meta: None,
            },
        )
        .await
        .expect_err("瞬态/鉴权错误不得回退新建会话");
        assert!(err.to_string().contains(msg), "got: {err}");
        rpc.shutdown().await;
        srv.await.expect("srv");
    }

    // 明确会话缺失时才允许回退 session/new。
    let (rpc, _in, mut peer) = duplex_rpc(2048);
    let srv = tokio::spawn(async move {
        let req1 = peer.recv().await;
        assert_eq!(req1["method"], "session/load");
        peer.send(
            &json!({ "id": req1["id"], "error": { "code": -32002, "message": "Session not found" } }),
        )
        .await;
        let req2 = peer.recv().await;
        assert_eq!(req2["method"], "session/new");
        peer.send(&json!({ "id": req2["id"], "result": { "sessionId": "sid-fresh" } }))
            .await;
    });
    let (sid, _, reset) = open_or_load_session(
        &rpc,
        OpenSessionReq {
            saved_id: Some("sid-gone".into()),
            cwd: "/tmp",
            mcp_json: &json!([]),
            mcp_servers: &[],
            prompt_mode: None,
            system_prompt: None,
            can_resume: false,
            extra_meta: None,
        },
    )
    .await
    .expect("会话缺失应回退新建");
    assert_eq!(sid, "sid-fresh");
    assert!(reset.is_some());
    srv.await.expect("srv");
    rpc.shutdown().await;
}

#[tokio::test]
async fn parameterized_effort_and_unsupported_acp_model_flags_fail_explicitly() {
    let (rpc, _in, mut peer) = duplex_rpc(4096);
    let live = LiveConn::for_test(Arc::clone(&rpc), "s-no-effort".into());
    let srv = tokio::spawn(async move {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/set_config_option");
        peer.send(&json!({
            "id": req["id"],
            "result": {
                "configOptions": [{ "id": "model", "currentValue": "m1", "options": [{ "value": "m1" }] }]
            }
        }))
        .await;
    });
    let err = parameters::apply(&live, "model", "m1", Some("high"))
        .await
        .expect_err("显式 effort 但无 thought_level 选项必须返回 InvalidInput");
    assert!(matches!(err, crate::traits::ProviderError::InvalidInput(_)));
    srv.await.expect("srv");
    rpc.shutdown().await;

    let (state, _rx) = AcpState::for_test(
        Arc::new(crate::acp::conn::StubAdapter),
        PermissionMode::Auto,
        None,
    );
    let session = crate::acp::session::AcpSession::from_state_for_test(state);
    for (fast, thinking, tier) in [
        (true, false, None),
        (false, true, None),
        (false, false, Some("1m")),
    ] {
        let err = session
            .set_model("default", None, fast, thinking, tier)
            .await
            .expect_err("不支持的选项必须显式拒绝");
        assert!(matches!(err, crate::traits::ProviderError::InvalidInput(_)));
    }
}
