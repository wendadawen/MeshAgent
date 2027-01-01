//! ACP 协议能力单测：thought_level、eagerMcpServers、exitCode 判败、摘要缺键、
//! 子代理串流过滤、原生 steer 与 session/resume。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, PermissionMode};
use serde_json::json;
use tokio::sync::mpsc;

use crate::acp::conn::{
    AcpState, DesiredModel, LiveConn, OpenSessionReq, StubAdapter, open_or_load_session,
    pump_inbound,
};
use crate::acp::map::{
    AcpSystemPromptMode, attach_session_system_prompt, detect_resume_capability,
    is_forwarded_child_tool_update, map_session_update_with_state, merge_session_meta,
};
use crate::acp::parameters;
use crate::acp::prompt::ActivePrompt;
use crate::acp::session::AcpSession;
use crate::agy::build_agy_session_meta;
use crate::process::version::{parse_semver, version_at_least};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::test_support::{TestPeer, duplex_rpc, recv_event};
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

pub(super) async fn setup_pair(
    permission: PermissionMode,
    native_steer: bool,
) -> (
    AcpSession,
    Arc<AcpState>,
    mpsc::UnboundedReceiver<DriverEvent>,
    TestPeer,
    Arc<JsonRpcClient>,
) {
    let (rpc, inbound_rx, peer) = duplex_rpc(16 * 1024);
    let (state, rx) = AcpState::for_test(Arc::new(StubAdapter), permission, Some("sid-1"));
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "sid-1".into());
    live.native_steer = native_steer;
    state.conn.set(Arc::new(live)).await;
    tokio::spawn(pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound_rx,
    ));
    let session = AcpSession::from_state_for_test(Arc::clone(&state));
    (session, state, rx, peer, rpc)
}

#[tokio::test]
async fn thought_level_and_eager_mcp_servers_work_with_version_gates() {
    assert_eq!(parse_semver("agy_acp_server_1.5.26"), Some((1, 5, 26)));
    assert_eq!(parse_semver("v1.5.0"), Some((1, 5, 0)));
    assert!(version_at_least(Some("1.5.26"), (1, 5, 26)));
    assert!(!version_at_least(Some("1.5.25"), (1, 5, 26)));

    let mcps = vec![ExternalMcpServer {
        name: "mesh_bg".into(),
        command: "node".into(),
        args: vec![],
        env: vec![],
    }];
    assert!(
        build_agy_session_meta(&json!({ "agentInfo": { "version": "1.5.25" } }), &mcps).is_none()
    );
    let eager = build_agy_session_meta(&json!({ "agentInfo": { "version": "1.5.26" } }), &mcps)
        .expect("eager meta");
    let mut params = json!({ "cwd": "/tmp" });
    attach_session_system_prompt(
        &mut params,
        Some(AcpSystemPromptMode::AntigravityAppend),
        Some("rules"),
    );
    merge_session_meta(&mut params, &eager);
    assert_eq!(
        params.pointer("/_meta/antigravity/systemPrompt/append"),
        Some(&json!("rules"))
    );
    assert_eq!(
        params.pointer("/_meta/antigravity/eagerMcpServers"),
        Some(&json!(["mesh_bg"]))
    );

    // category: thought_level 映射（非 id == thought_level 也可识别）
    let (rpc, _in, mut peer) = duplex_rpc(4096);
    let live = LiveConn::for_test(rpc, "sid-1".into());

    let server_task = tokio::spawn(async move {
        let req1 = peer.recv().await;
        assert_eq!(req1["method"], "session/set_config_option");
        assert_eq!(req1["params"]["configId"], "model");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req1["id"],
            "result": {
                "configOptions": [
                    { "id": "model", "currentValue": "gemini-2.5-flash", "options": [{ "value": "gemini-2.5-flash" }] },
                    { "id": "thinking_budget", "category": "thought_level", "currentValue": "low", "options": [{ "value": "low" }, { "value": "high" }] }
                ]
            }
        }))
        .await;
        let req2 = peer.recv().await;
        assert_eq!(req2["params"]["configId"], "thinking_budget");
        assert_eq!(req2["params"]["value"], "high");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req2["id"],
            "result": {
                "configOptions": [
                    { "id": "model", "currentValue": "gemini-2.5-flash", "options": [{ "value": "gemini-2.5-flash" }] },
                    { "id": "thinking_budget", "category": "thought_level", "currentValue": "high", "options": [{ "value": "low" }, { "value": "high" }] }
                ]
            }
        }))
        .await;
    });

    parameters::apply(&live, "model", "gemini-2.5-flash", Some("high"))
        .await
        .expect("apply thought_level");
    server_task.await.expect("server ok");

    // 无 thought_level 选项时：显式传入 effort 必须报 InvalidInput，未指定 effort 则平滑通过。
    let (rpc2, _in2, mut peer2) = duplex_rpc(4096);
    let live2 = LiveConn::for_test(rpc2, "sid-1".into());
    let old_task = tokio::spawn(async move {
        for _ in 0..2 {
            let req = peer2.recv().await;
            peer2
                .send(&json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "configOptions": [
                            { "id": "model", "currentValue": "legacy-model", "options": [{ "value": "legacy-model" }] }
                        ]
                    }
                }))
                .await;
        }
    });
    assert!(matches!(
        parameters::apply(&live2, "model", "legacy-model", Some("high")).await,
        Err(ProviderError::InvalidInput(_))
    ));
    parameters::apply(&live2, "model", "legacy-model", None)
        .await
        .expect("未显式传 effort 且无 thought_level 时应平滑通过");
    old_task.await.expect("old server ok");
}

#[tokio::test]
async fn exit_code_brief_keys_and_child_tool_filtering() {
    let failed = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-1",
                "status": "completed",
                "rawOutput": { "exitCode": 1, "combinedOutput": "boom" }
            }
        }),
        true,
    );
    assert!(matches!(
        failed.as_slice(),
        [DriverEvent::ToolFinished { ok: false, output_summary, .. }] if output_summary.contains("boom")
    ));

    let passed = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-2",
                "status": "completed",
                "rawOutput": { "exitCode": 0, "combinedOutput": "ok!" }
            }
        }),
        true,
    );
    assert!(matches!(
        passed.as_slice(),
        [DriverEvent::ToolFinished { ok: true, output_summary, .. }] if output_summary.contains("ok!")
    ));

    let started = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "cmd-3",
                "kind": "execute",
                "rawInput": { "CommandLine": "cargo test" }
            }
        }),
        true,
    );
    assert!(matches!(
        started.as_slice(),
        [DriverEvent::ToolStarted { input_summary, .. }] if input_summary.contains("cargo test")
    ));

    let child_update = json!({
        "sessionId": "11111111-1111-1111-1111-111111111111",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "22222222-2222-2222-2222-222222222222:call-9",
            "kind": "execute",
            "title": "child noisy cmd"
        }
    });
    assert!(is_forwarded_child_tool_update(&child_update));
    let own_update = json!({
        "sessionId": "11111111-1111-1111-1111-111111111111",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "11111111-1111-1111-1111-111111111111:call-9",
            "kind": "execute",
            "title": "own cmd"
        }
    });
    assert!(!is_forwarded_child_tool_update(&own_update));
    let plain_colon = json!({
        "sessionId": "sid-1",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "ns:call-9",
            "kind": "execute"
        }
    });
    assert!(!is_forwarded_child_tool_update(&plain_colon));

    let (rpc, _in, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "11111111-1111-1111-1111-111111111111".into(), tx);
    prompt.update(&child_update).await;
    assert!(rx.try_recv().is_err());
    prompt.update(&own_update).await;
    assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
}

#[tokio::test]
async fn native_steer_and_session_resume_priority() {
    let (legacy, _st, _rx, _peer, _rpc) = setup_pair(PermissionMode::Ask, false).await;
    let err = legacy
        .steer(&TurnInput::text("hi"))
        .await
        .expect_err("unsupported");
    assert!(matches!(err, ProviderError::Unsupported(_)));

    let (session, _state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Ask, true).await;
    session
        .send_turn(TurnInput::text("first"))
        .await
        .expect("send first");
    let first_req = peer.recv().await;
    assert_eq!(first_req["method"], "session/prompt");

    session
        .steer(&TurnInput::text("steer now"))
        .await
        .expect("steer ok");
    let steer_req = peer.recv().await;
    assert_eq!(steer_req["method"], "session/prompt");
    assert_eq!(steer_req["params"]["prompt"][0]["text"], "steer now");

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": {
            "stopReason": "end_turn",
            "usage": { "inputTokens": 100, "outputTokens": 20, "totalTokens": 120 }
        }
    }))
    .await;
    assert!(rx.try_recv().is_err());

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": steer_req["id"],
        "result": {
            "stopReason": "end_turn",
            "usage": { "inputTokens": 50, "outputTokens": 30, "totalTokens": 80 }
        }
    }))
    .await;
    match recv_event(&mut rx).await {
        DriverEvent::TurnFinished {
            ok: true,
            usage: Some(u),
            ..
        } => {
            assert_eq!(u.input_tokens, 150);
            assert_eq!(u.output_tokens, 50);
            assert_eq!(u.total_tokens, 200);
        }
        other => panic!("expected TurnFinished with accumulated usage, got {other:?}"),
    }

    assert!(detect_resume_capability(&json!({
        "agentCapabilities": { "sessionCapabilities": { "resume": {} } }
    })));
    assert!(!detect_resume_capability(&json!({
        "agentCapabilities": { "loadSession": true }
    })));

    let (rpc, _in, mut peer) = duplex_rpc(4096);
    let srv = tokio::spawn(async move {
        let req1 = peer.recv().await;
        assert_eq!(req1["method"], "session/resume");
        peer.send(&json!({ "jsonrpc": "2.0", "id": req1["id"], "error": { "code": -32002, "message": "not resumable" } }))
            .await;
        let req2 = peer.recv().await;
        assert_eq!(req2["method"], "session/load");
        peer.send(
            &json!({ "jsonrpc": "2.0", "id": req2["id"], "result": { "sessionId": "sid-old" } }),
        )
        .await;
    });
    let (sid, _res, reset) = open_or_load_session(
        &rpc,
        OpenSessionReq {
            saved_id: Some("sid-old".into()),
            cwd: "/tmp",
            mcp_json: &json!([]),
            mcp_servers: &[],
            prompt_mode: None,
            system_prompt: None,
            can_resume: true,
            extra_meta: None,
        },
    )
    .await
    .expect("fallback to load");
    assert_eq!(sid, "sid-old");
    assert!(reset.is_none());
    srv.await.expect("srv ok");
}

#[tokio::test]
async fn interrupt_shuts_down_conn_when_steered_prompt_hangs_past_cancel_grace() {
    let (mut session, _state, mut rx, mut peer, rpc) = setup_pair(PermissionMode::Auto, true).await;
    session.set_cancel_grace_for_test(Duration::from_millis(50));
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send main");
    let first_req = peer.recv().await;
    session
        .steer(&TurnInput::text("steered"))
        .await
        .expect("steer ok");
    let steer_req = peer.recv().await;
    assert_eq!(steer_req["method"], "session/prompt");

    // 触发打断：立即回复主 prompt，但故意保持连接打开且不回复 steer_req，验证超宽限期后主动关停连接。
    session.interrupt().await.expect("interrupt");
    let cancel_notif = peer.recv().await;
    assert_eq!(cancel_notif["method"], "session/cancel");
    peer.send(&json!({ "jsonrpc": "2.0", "id": first_req["id"], "result": { "stopReason": "cancelled" } }))
        .await;
    let mut got_finish = false;
    for _ in 0..3 {
        match recv_event(&mut rx).await {
            DriverEvent::TurnFinished {
                interrupted: true, ..
            } => {
                got_finish = true;
                break;
            }
            DriverEvent::ProcessStateChanged { alive: false } => {}
            other => panic!("意外事件: {other:?}"),
        }
    }
    assert!(got_finish);
    assert!(rpc.is_closed(), "悬挂插话超时后必须主动关闭连接");
}

#[tokio::test]
async fn dual_models_and_config_options_syncs_parameterized_model_effort_and_default() {
    let (rpc, _inbound, mut peer) = duplex_rpc(16 * 1024);
    let (state, _rx) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Auto, None);
    let session_res = json!({
        "sessionId": "sid-dual",
        "models": {
            "currentModelId": "model-alpha-high",
            "availableModels": [
                { "modelId": "model-alpha-high", "name": "Model Alpha (High)" },
                { "modelId": "model-alpha-xhigh", "name": "Model Alpha (XHigh)" },
                { "modelId": "model-alpha-low", "name": "Model Alpha (Low)" }
            ]
        },
        "configOptions": [
            {
                "id": "llm_model",
                "category": "model",
                "currentValue": "model-alpha",
                "options": [
                    { "value": "model-alpha", "name": "Model Alpha" },
                    { "value": "model-beta", "name": "Model Beta" }
                ]
            },
            {
                "id": "thought_level",
                "category": "thought_level",
                "currentValue": "high",
                "options": [
                    { "value": "low", "name": "Low" },
                    { "value": "high", "name": "High" },
                    { "value": "xhigh", "name": "XHigh" }
                ]
            }
        ]
    });
    let live = LiveConn::from_session_response(rpc, "sid-dual".into(), &session_res, vec![], false);

    let cfg_reply = |model: &str, level: &str| {
        json!({
            "configOptions": [
                {
                    "id": "llm_model",
                    "category": "model",
                    "currentValue": model,
                    "options": [{ "value": "model-alpha" }, { "value": "model-beta" }]
                },
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "currentValue": level,
                    "options": [{ "value": "low" }, { "value": "high" }, { "value": "xhigh" }]
                }
            ]
        })
    };

    let srv = tokio::spawn(async move {
        let mut cur_model = "model-alpha".to_string();
        let mut cur_level = "high".to_string();
        let mut seen = Vec::new();
        for _ in 0..6 {
            let req = peer.recv().await;
            assert_eq!(req["method"], "session/set_config_option");
            let cid = req["params"]["configId"].as_str().unwrap().to_string();
            let val = req["params"]["value"].as_str().unwrap().to_string();
            if cid == "llm_model" {
                cur_model = val.clone();
            } else if cid == "thought_level" {
                cur_level = val.clone();
            }
            seen.push((cid, val));
            peer.send(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": cfg_reply(&cur_model, &cur_level),
            }))
            .await;
        }
        seen
    });

    // 1. 常规族 + 推理强度：必须发基础模型 ID，绝不能发旧版组合 ID `model-alpha-xhigh`。
    state
        .sync_model_to(
            &live,
            &DesiredModel {
                model: "model-alpha".into(),
                effort: Some("xhigh".into()),
            },
        )
        .await
        .expect("参数化切 model + effort 应成功");

    // 2. 旧会话遗留组合 ID：映射到基础模型族并保留后缀强度 `low`。
    state
        .sync_model_to(
            &live,
            &DesiredModel {
                model: "model-alpha-low".into(),
                effort: None,
            },
        )
        .await
        .expect("组合 ID 兼容映射应成功");

    // 3. 切回 default：必须同时恢复服务端初始默认模型与默认 thought_level (`high`)。
    state
        .sync_model_to(
            &live,
            &DesiredModel {
                model: "default".into(),
                effort: None,
            },
        )
        .await
        .expect("切回 default 应同时恢复默认推理档位");

    let seen = srv.await.expect("srv ok");
    assert_eq!(
        seen,
        vec![
            ("llm_model".into(), "model-alpha".into()),
            ("thought_level".into(), "xhigh".into()),
            ("llm_model".into(), "model-alpha".into()),
            ("thought_level".into(), "low".into()),
            ("llm_model".into(), "model-alpha".into()),
            ("thought_level".into(), "high".into()),
        ]
    );
}

#[tokio::test]
async fn prompt_write_cancel_converges_cleanly_without_orphan_prompt() {
    let (rpc, inbound, mut peer) = duplex_rpc(16);
    let (state, mut rx) =
        AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Auto, Some("s-wr"));
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "s-wr".into());
    live.native_steer = true;
    state.conn.set(Arc::new(live)).await;
    tokio::spawn(crate::acp::conn::pump_inbound(
        Arc::clone(&state),
        rpc,
        inbound,
    ));
    let mut session = AcpSession::from_state_for_test(state);
    session.set_cancel_grace_for_test(Duration::from_millis(500));
    session
        .send_turn(TurnInput::text(
            "这是一段远超过十六字节缓冲区的测试提示词正文",
        ))
        .await
        .expect("send_turn");
    tokio::task::yield_now().await;
    // 主 session/prompt 尚未写完前，active_steer 尚未注册，并发 steer 不得抢跑主包。
    assert!(matches!(
        session.steer(&TurnInput::text("抢跑插话")).await,
        Err(ProviderError::Unsupported(_))
    ));
    session.interrupt().await.expect("写帧期并发打断");
    let prompt_req = peer.recv().await;
    assert_eq!(prompt_req["method"], "session/prompt");
    assert_eq!(peer.recv().await["method"], "session/cancel");
    peer.send(&json!({"id": prompt_req["id"], "result": {"stopReason": "cancelled"}}))
        .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    assert!(session.process_status().await.alive);
}
