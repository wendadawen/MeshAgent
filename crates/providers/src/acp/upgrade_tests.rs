//! Phase 3-B3 专项单测：thought_level、eagerMcpServers、exitCode 判败、摘要缺键、
//! 子代理串流过滤、原生 steer 与 session/resume。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, PermissionMode, ProviderInfo, ProviderKind};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc};

use crate::acp::AcpAdapter;
use crate::acp::conn::{
    AcpState, DesiredModel, LiveConn, OpenSessionReq, open_or_load_session, pump_inbound,
};
use crate::acp::map::{
    AcpSystemPromptMode, attach_session_system_prompt, detect_resume_capability,
    is_forwarded_child_tool_update, map_session_update, merge_session_meta, parse_semver,
    version_at_least,
};
use crate::acp::parameters;
use crate::acp::prompt::ActivePrompt;
use crate::acp::session::AcpSession;
use crate::agy::build_agy_session_meta;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags, unavailable_provider_info};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

struct DummyAdapter;

#[async_trait]
impl AcpAdapter for DummyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> (ProviderInfo, Vec<crate::acp::AcpModel>) {
        (
            unavailable_provider_info(ProviderKind::Agy, "Dummy", "ACP"),
            Vec::new(),
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Err(ProviderError::Unavailable("test".into()))
    }
}

pub(super) type Lines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;
pub(super) type Writer = tokio::io::WriteHalf<tokio::io::DuplexStream>;

pub(super) async fn setup_pair(
    permission: PermissionMode,
    native_steer: bool,
) -> (
    AcpSession,
    Arc<AcpState>,
    mpsc::UnboundedReceiver<DriverEvent>,
    Lines,
    Writer,
    Arc<JsonRpcClient>,
) {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, inbound_rx) = JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let (events, rx) = mpsc::unbounded_channel();
    let state = Arc::new(AcpState {
        adapter: Arc::new(DummyAdapter),
        cached_models: Arc::new(Mutex::new(Vec::new())),
        cwd: std::env::temp_dir(),
        mcp_servers: Vec::new(),
        system_prompt: None,
        events,
        external_id: Mutex::new(Some("sid-1".into())),
        desired_model: Mutex::new(DesiredModel {
            model: "default".into(),
            effort: None,
        }),
        known_models: Mutex::new(Vec::new()),
        permission: Mutex::new(permission),
        conn: ConnSlot::default(),
        ready_gate: Mutex::new(()),
        approvals: PendingMap::default(),
        questions: PendingMap::default(),
        flags: TurnFlags::default(),
        active_prompt: Mutex::new(None),
        active_steer: Mutex::new(None),
    });
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "sid-1".into());
    live.native_steer = native_steer;
    state.conn.set(Arc::new(live)).await;
    tokio::spawn(pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound_rx,
    ));
    let session = AcpSession::from_state_for_test(Arc::clone(&state));
    (session, state, rx, BufReader::new(sr).lines(), sw, rpc)
}

pub(super) async fn send_json(w: &mut Writer, value: &Value) {
    let line = format!("{}\n", serde_json::to_string(value).expect("ser"));
    w.write_all(line.as_bytes()).await.expect("write");
    w.flush().await.expect("flush");
}

pub(super) async fn recv_json(lines: &mut Lines) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .expect("read timeout")
        .expect("read err")
        .expect("eof");
    serde_json::from_str(&line).expect("parse json")
}

pub(super) async fn recv_event(rx: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("event timeout")
        .expect("event closed")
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
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, mut sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, _in) = JsonRpcClient::new(ch, raw_rx);
    let live = LiveConn::for_test(Arc::new(rpc), "sid-1".into());
    let mut server_lines = BufReader::new(sr).lines();

    let server_task = tokio::spawn(async move {
        let req1 = recv_json(&mut server_lines).await;
        assert_eq!(req1["method"], "session/set_config_option");
        assert_eq!(req1["params"]["configId"], "model");
        send_json(
            &mut sw,
            &json!({
                "jsonrpc": "2.0",
                "id": req1["id"],
                "result": {
                    "configOptions": [
                        { "id": "model", "currentValue": "gemini-3.8-flash", "options": [{ "value": "gemini-3.8-flash" }] },
                        { "id": "thinking_budget", "category": "thought_level", "currentValue": "low", "options": [{ "value": "low" }, { "value": "high" }] }
                    ]
                }
            }),
        )
        .await;
        let req2 = recv_json(&mut server_lines).await;
        assert_eq!(req2["params"]["configId"], "thinking_budget");
        assert_eq!(req2["params"]["value"], "high");
        send_json(
            &mut sw,
            &json!({
                "jsonrpc": "2.0",
                "id": req2["id"],
                "result": {
                    "configOptions": [
                        { "id": "model", "currentValue": "gemini-3.8-flash", "options": [{ "value": "gemini-3.8-flash" }] },
                        { "id": "thinking_budget", "category": "thought_level", "currentValue": "high", "options": [{ "value": "low" }, { "value": "high" }] }
                    ]
                }
            }),
        )
        .await;
    });

    let desired = DesiredModel {
        model: "gemini-3.8-flash".into(),
        effort: Some("high".into()),
    };
    parameters::apply(&live, "gemini-3.8-flash", &desired)
        .await
        .expect("apply thought_level");
    server_task.await.expect("server ok");

    // 旧版无 thought_level 选项时平滑跳过不报错
    let (c2, s2) = tokio::io::duplex(4096);
    let (cr2, cw2) = tokio::io::split(c2);
    let (sr2, mut sw2) = tokio::io::split(s2);
    let (ch2, raw_rx2) = NdjsonChannel::from_streams(cw2, cr2);
    let (rpc2, _in2) = JsonRpcClient::new(ch2, raw_rx2);
    let live2 = LiveConn::for_test(Arc::new(rpc2), "sid-1".into());
    let mut lines2 = BufReader::new(sr2).lines();
    let old_task = tokio::spawn(async move {
        let req1 = recv_json(&mut lines2).await;
        send_json(
            &mut sw2,
            &json!({
                "jsonrpc": "2.0",
                "id": req1["id"],
                "result": {
                    "configOptions": [
                        { "id": "model", "currentValue": "legacy-model", "options": [{ "value": "legacy-model" }] }
                    ]
                }
            }),
        )
        .await;
    });
    parameters::apply(&live2, "legacy-model", &desired)
        .await
        .expect("legacy without thought_level should succeed");
    old_task.await.expect("old server ok");
}

#[tokio::test]
async fn exit_code_brief_keys_and_child_tool_filtering() {
    let failed = map_session_update(&json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "cmd-1",
            "status": "completed",
            "rawOutput": { "exitCode": 1, "combinedOutput": "boom" }
        }
    }));
    assert!(matches!(
        failed.as_slice(),
        [DriverEvent::ToolFinished { ok: false, output_summary, .. }] if output_summary.contains("boom")
    ));

    let passed = map_session_update(&json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "cmd-2",
            "status": "completed",
            "rawOutput": { "exitCode": 0, "combinedOutput": "ok!" }
        }
    }));
    assert!(matches!(
        passed.as_slice(),
        [DriverEvent::ToolFinished { ok: true, output_summary, .. }] if output_summary.contains("ok!")
    ));

    let started = map_session_update(&json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "cmd-3",
            "kind": "execute",
            "rawInput": { "CommandLine": "cargo test" }
        }
    }));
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

    let (io, _peer) = tokio::io::duplex(1024);
    let (r, w) = tokio::io::split(io);
    let (ch, raw) = NdjsonChannel::from_streams(w, r);
    let (rpc, _in) = JsonRpcClient::new(ch, raw);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(
        Arc::new(rpc),
        "11111111-1111-1111-1111-111111111111".into(),
        tx,
    );
    prompt.update(&child_update).await;
    assert!(rx.try_recv().is_err());
    prompt.update(&own_update).await;
    assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
}

#[tokio::test]
async fn native_steer_and_session_resume_priority() {
    let (legacy, _st, _rx, _lines, _sw, _rpc) = setup_pair(PermissionMode::Ask, false).await;
    let err = legacy
        .steer(&TurnInput::text("hi"))
        .await
        .expect_err("unsupported");
    assert!(matches!(err, ProviderError::Unsupported(_)));

    let (session, _state, mut rx, mut lines, mut sw, _rpc) =
        setup_pair(PermissionMode::Ask, true).await;
    session
        .send_turn(TurnInput::text("first"))
        .await
        .expect("send first");
    let first_req = recv_json(&mut lines).await;
    assert_eq!(first_req["method"], "session/prompt");

    session
        .steer(&TurnInput::text("steer now"))
        .await
        .expect("steer ok");
    let steer_req = recv_json(&mut lines).await;
    assert_eq!(steer_req["method"], "session/prompt");
    assert_eq!(steer_req["params"]["prompt"][0]["text"], "steer now");

    send_json(
        &mut sw,
        &json!({
            "jsonrpc": "2.0",
            "id": first_req["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 100, "outputTokens": 20, "totalTokens": 120 }
            }
        }),
    )
    .await;
    assert!(rx.try_recv().is_err());

    send_json(
        &mut sw,
        &json!({
            "jsonrpc": "2.0",
            "id": steer_req["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 50, "outputTokens": 30, "totalTokens": 80 }
            }
        }),
    )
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

    let (c, s) = tokio::io::duplex(4096);
    let (cr, cw) = tokio::io::split(c);
    let (sr, mut sw) = tokio::io::split(s);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, _in) = JsonRpcClient::new(ch, raw_rx);
    let mut lines = BufReader::new(sr).lines();
    let srv = tokio::spawn(async move {
        let req1 = recv_json(&mut lines).await;
        assert_eq!(req1["method"], "session/resume");
        send_json(
            &mut sw,
            &json!({ "jsonrpc": "2.0", "id": req1["id"], "error": { "code": -32002, "message": "not resumable" } }),
        )
        .await;
        let req2 = recv_json(&mut lines).await;
        assert_eq!(req2["method"], "session/load");
        send_json(
            &mut sw,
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
    let (mut session, _state, mut rx, mut lines, mut sw, rpc) =
        setup_pair(PermissionMode::Auto, true).await;
    session.set_cancel_grace_for_test(Duration::from_millis(50));
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send main");
    let first_req = recv_json(&mut lines).await;
    session
        .steer(&TurnInput::text("steered"))
        .await
        .expect("steer ok");
    let steer_req = recv_json(&mut lines).await;
    assert_eq!(steer_req["method"], "session/prompt");

    // 触发打断：立即回复主 prompt，但故意保持连接打开且不回复 steer_req，验证超宽限期后主动关停连接。
    session.interrupt().await.expect("interrupt");
    let cancel_notif = recv_json(&mut lines).await;
    assert_eq!(cancel_notif["method"], "session/cancel");
    send_json(
        &mut sw,
        &json!({ "jsonrpc": "2.0", "id": first_req["id"], "result": { "stopReason": "cancelled" } }),
    )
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
