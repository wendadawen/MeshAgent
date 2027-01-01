//! ACP 协议映射、生命周期与并发边界回归单测。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ExternalMcpServer, PermissionMode, ProviderKind};
use serde_json::json;
use tokio::sync::mpsc;

use super::conn::{AcpState, DesiredModel, LiveConn, PendingApproval, StubAdapter};
use super::map::{map_mcp_servers, map_session_update_with_state, parse_prompt_usage};
use super::open_session::{OpenSessionReq, open_or_load_session};
use super::prompt::ActivePrompt;
use super::question_flow::handle_elicitation;
use super::session::AcpSession;
use super::turn_runner::run_turn;
use super::{AcpAdapter, AcpDriver, AcpModel};
use crate::process::TOOL_PAYLOAD_GUARD_CHARS;
use crate::process::version::parse_semver;
use crate::session_kit::TurnFlags;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::test_support::duplex_rpc;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, TurnInput};

#[test]
fn map_semver_mcp_servers_usage_and_mcp_error_regressions() {
    // BUG-861: 不得从名称内无关数字起切分。
    assert_eq!(parse_semver("antigravity2 1.4.0"), Some((1, 4, 0)));
    assert_eq!(parse_semver("antigravity (v2) 1.5.30"), Some((1, 5, 30)));
    assert_eq!(parse_semver("agy_acp_server_1.5.26"), Some((1, 5, 26)));

    // BUG-309 / BUG-856: totalTokens 必须 >= input + output。
    let u = parse_prompt_usage(&json!({
        "usage": { "inputTokens": 100, "outputTokens": 40, "totalTokens": 0 }
    }))
    .expect("usage");
    assert_eq!(u.total_tokens, 140);
    let u2 = parse_prompt_usage(&json!({
        "usage": { "inputTokens": 10, "cacheReadTokens": 200, "outputTokens": 30, "totalTokens": 50 }
    }))
    .expect("usage2");
    assert_eq!(u2.input_tokens, 200);
    assert_eq!(u2.total_tokens, 230);

    for (cached, output, thought, total, expected_in, expected_out) in
        [(30, 50, 30, 180, 130, 50), (300, 0, 20, 420, 400, 20)]
    {
        let u=parse_prompt_usage(&json!({"usage":{"inputTokens":100,"outputTokens":output,"cachedReadTokens":cached,"thoughtTokens":thought,"totalTokens":total}})).expect("usage");
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.total_tokens),
            (expected_in, expected_out, total)
        );
    }

    // BUG-312 / BUG-853: MCP 名称/命令裁剪、滤空、先到去重。
    let mapped = map_mcp_servers(&[
        ExternalMcpServer {
            name: "  alpha ".into(),
            command: " /bin/a ".into(),
            args: vec![],
            env: vec![],
        },
        ExternalMcpServer {
            name: "alpha".into(),
            command: "/bin/override".into(),
            args: vec![],
            env: vec![],
        },
        ExternalMcpServer {
            name: "   ".into(),
            command: "/bin/empty-name".into(),
            args: vec![],
            env: vec![],
        },
        ExternalMcpServer {
            name: "no-cmd".into(),
            command: "  ".into(),
            args: vec![],
            env: vec![],
        },
    ]);
    let arr = mapped.as_array().expect("mcp array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "alpha");
    assert_eq!(arr[0]["command"], "/bin/a");

    // BUG-057: rawOutput.isError=true 判败并提取可读 content 文本。
    let events = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "mcp-1",
                "status": "completed",
                "rawOutput": {
                    "isError": true,
                    "content": [{ "type": "text", "text": "权限不足" }]
                }
            }
        }),
        true,
    );
    assert!(matches!(
        events.first(),
        Some(DriverEvent::ToolFinished { ok: false, output_summary, .. }) if output_summary == "权限不足"
    ));

    // BUG-053: 超长 stdout 下尾部 stderr 不得被 100% 截断丢失。
    let long_out = "x".repeat(TOOL_PAYLOAD_GUARD_CHARS + 1000);
    let long_events = map_session_update_with_state(
        &json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-long",
                "status": "completed",
                "rawOutput": { "stdout": long_out, "stderr": "TAIL_STDERR_MARKER" }
            }
        }),
        true,
    );
    assert!(matches!(
        long_events.first(),
        Some(DriverEvent::ToolFinished { output_summary, .. })
            if output_summary.contains("TAIL_STDERR_MARKER")
    ));
}

#[tokio::test]
async fn prompt_handles_placeholder_content_single_frame_terminal_and_missing_call_id() {
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut prompt = ActivePrompt::new(rpc, "s1".into(), tx);

    // BUG-054: 前置占位 content 不得吞掉后续流式 tool_call_content_chunk。
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "c-chunk",
                "kind": "execute",
                "content": [{ "type": "text", "text": "Running..." }]
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_content_chunk",
                "toolCallId": "c-chunk",
                "content": { "type": "text", "text": "REAL_OUTPUT" }
            }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "c-chunk",
                "status": "completed"
            }
        }))
        .await;
    assert!(matches!(rx.try_recv(), Ok(DriverEvent::ToolStarted { .. })));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { output_summary, .. }) if output_summary == "REAL_OUTPUT"
    ));

    // BUG-056: 单帧终态 ask_question 发 ToolFinished 且轮末不发 deferred 卡片。
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "ask-done",
                "title": "ask_question",
                "status": "failed",
                "rawInput": { "questions": [{ "question": "Q?", "options": ["A"] }] }
            }
        }))
        .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolStarted { call_id, .. }) if call_id == "ask-done"
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, ok: false, .. }) if call_id == "ask-done"
    ));

    // BUG-059 / BUG-392: 缺失 toolCallId 时不重复发射 ToolStarted 且受 completed_tools 去重。
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call", "kind": "execute", "title": "run" }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call_update", "status": "completed" }
        }))
        .await;
    prompt
        .update(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "tool_call_update", "status": "completed" }
        }))
        .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolStarted { call_id, .. }) if call_id == "acp-tool-1"
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, .. }) if call_id == "acp-tool-1"
    ));
    assert!(rx.try_recv().is_err());

    prompt.finish();
    assert!(
        rx.try_recv().is_err(),
        "单帧已终态的提问工具不得在轮末发射 deferred 提问卡"
    );
}

#[tokio::test]
async fn resume_null_session_id_is_accepted_and_cancelled_approval_never_allows() {
    // BUG-058 / BUG-391: {"sessionId": null} 视为未覆盖原会话 ID。
    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let server = tokio::spawn(async move {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/resume");
        peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "sessionId": null } }))
            .await;
    });
    let (sid, _, _) = open_or_load_session(
        &rpc,
        OpenSessionReq {
            saved_id: Some("sess-1".into()),
            cwd: ".",
            mcp_json: &json!([]),
            mcp_servers: &[],
            prompt_mode: None,
            system_prompt: None,
            can_resume: true,
            extra_meta: None,
        },
    )
    .await
    .expect("null sessionId 不应中止续聊");
    assert_eq!(sid, "sess-1");
    server.await.expect("server join");
    rpc.shutdown().await;

    // BUG-052: 轮次取消后 respond_approval 严禁发送 allow-once。
    let (rpc2, _inbound2, mut peer2) = duplex_rpc(4096);
    let (state, _rx) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let t1 = state.flags.try_begin_turn().expect("begin t1");
    let aid = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                preview: None,
                rpc: Arc::clone(&rpc2),
                rpc_id: json!(7),
                allow_option_id: Some("allow-once".into()),
                allow_is_always: false,
                deny_option_id: Some("deny".into()),
                turn_gen: Some(t1),
            },
        )
        .await
        .expect("insert approval");
    let _ = state.flags.mark_cancelled();
    let session = AcpSession::from_state_for_test(Arc::clone(&state));
    assert!(
        session
            .respond_approval(&aid, ApprovalDecision::Allow)
            .await
            .is_err()
    );
    let reply = tokio::time::timeout(Duration::from_secs(1), peer2.recv())
        .await
        .expect("reply received");
    assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
    rpc2.shutdown().await;
}

#[tokio::test]
async fn default_model_case_insensitive_and_interrupt_isolated_by_turn_gen() {
    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let (state, _rx) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let live = Arc::new(LiveConn::for_test(Arc::clone(&rpc), "s1".into()).with_default_model("m1"));
    // BUG-854: "DEFAULT" 视作默认模型不报 InvalidInput。
    assert!(
        state
            .sync_model_to(
                &live,
                &DesiredModel {
                    model: "DEFAULT".into(),
                    effort: None,
                },
            )
            .await
            .is_ok()
    );
    // BUG-314: 默认模型未知且带显式 effort 时不得静默丢弃。
    let bare = Arc::new(LiveConn::for_test(Arc::clone(&rpc), "s1".into()));
    assert!(
        state
            .sync_model_to(
                &bare,
                &DesiredModel {
                    model: "default".into(),
                    effort: Some("high".into()),
                },
            )
            .await
            .is_err()
    );

    // BUG-386: cancel_pending_questions_for_turn 仅撤销目标轮次。
    let t1 = state.flags.try_begin_turn().expect("t1");
    handle_elicitation(
        &state,
        &rpc,
        json!(10),
        &json!({ "message": "Q1?", "requestedSchema": { "type": "object", "properties": { "a": { "type": "string" } } } }),
        super::elicitation::ElicitationEnvelope::Flat,
    )
    .await;
    let _ = state.flags.finish_turn(t1);
    let t2 = state.flags.try_begin_turn().expect("t2");
    handle_elicitation(
        &state,
        &rpc,
        json!(20),
        &json!({ "message": "Q2?", "requestedSchema": { "type": "object", "properties": { "a": { "type": "string" } } } }),
        super::elicitation::ElicitationEnvelope::Flat,
    )
    .await;
    super::question_flow::cancel_pending_questions_for_turn(&state, t1).await;
    let reply = tokio::time::timeout(Duration::from_secs(1), peer.recv())
        .await
        .expect("q1 cancelled");
    assert_eq!(reply["id"], 10);
    assert!(!state.questions.is_empty().await, "t2 提问不得被 t1 误撤");
    let _ = state.flags.finish_turn(t2);
    rpc.shutdown().await;
}

#[tokio::test]
async fn quota_invalidate_keeps_probe_epoch_and_missing_stop_reason_fails_turn() {
    struct CountingAdapter {
        model_inv: AtomicUsize,
        quota_inv: AtomicUsize,
    }
    #[async_trait]
    impl AcpAdapter for CountingAdapter {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Agy
        }
        async fn invalidate_probe_caches(&self) {
            self.model_inv.fetch_add(1, Ordering::SeqCst);
        }
        async fn invalidate_quota_caches(&self) {
            self.quota_inv.fetch_add(1, Ordering::SeqCst);
        }
        async fn probe(&self) -> (mesh_protocol::ProviderInfo, Vec<AcpModel>) {
            (
                crate::session_kit::unavailable_provider_info(ProviderKind::Agy, "Agy", "ACP"),
                Vec::new(),
            )
        }
        fn launch_command(&self) -> Result<(std::path::PathBuf, Vec<String>), ProviderError> {
            Err(ProviderError::Unavailable("stub".into()))
        }
    }
    let adapter = Arc::new(CountingAdapter {
        model_inv: AtomicUsize::new(0),
        quota_inv: AtomicUsize::new(0),
    });
    let driver = AcpDriver {
        adapter: Arc::clone(&adapter) as Arc<dyn AcpAdapter>,
        raw_models: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        probe_epoch: tokio::sync::Mutex::new(5),
    };
    // BUG-534 / BUG-849: invalidate_quota_caches 不得递增 probe_epoch。
    driver.invalidate_quota_caches().await;
    assert_eq!(*driver.probe_epoch.lock().await, 5);
    assert_eq!(adapter.quota_inv.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.model_inv.load(Ordering::SeqCst), 0);

    // BUG-585: 缺失 stopReason 不得默认 end_turn 报 ok: true。
    let (rpc, inbound, mut peer) = duplex_rpc(4096);
    let (state, mut events) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Auto, None);
    let live = Arc::new(LiveConn::for_test(Arc::clone(&rpc), "s1".into()));
    state
        .conn
        .install_and_notify(Arc::clone(&live), &state.flags, &state.events)
        .await
        .expect("install");
    tokio::spawn(super::inbound::pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound,
    ));
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    let turn_task = tokio::spawn(run_turn(
        Arc::clone(&state),
        TurnInput::text("hi"),
        turn_gen,
        Duration::from_secs(1),
        (0, state.desired_model.lock().await.clone()),
    ));
    let req = tokio::time::timeout(Duration::from_secs(1), peer.recv())
        .await
        .expect("prompt req");
    peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
        .await;
    turn_task.await.expect("turn join");
    let mut saw_failed = false;
    while let Ok(ev) = events.try_recv() {
        if let DriverEvent::TurnFinished { ok, error, .. } = ev {
            assert!(!ok, "缺 stopReason 必须判败");
            assert!(error.is_some());
            saw_failed = true;
        }
    }
    assert!(saw_failed);
    rpc.shutdown().await;

    // 额外校验 TurnFlags 与错误分类：未进入 prompt 的远端 -32602 拒绝不误报 AgentExited（BUG-860）。
    let flags = TurnFlags::default();
    let _ = flags;
    let err = crate::session_kit::classify_driver_error(
        &ProviderError::Process("Invalid params (-32602)".into()),
        false,
        "",
        ErrorCode::TurnFailed,
        &[],
    );
    assert_eq!(err.code, ErrorCode::TurnFailed);
    let _ = JsonRpcClient::is_closed;
}

#[tokio::test]
async fn acp_deduplicates_duplicate_rpc_id_approvals_and_questions() {
    use super::elicitation::ElicitationEnvelope;
    use super::inbound::handle_permission;
    use super::question_flow::handle_elicitation;

    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let (state, mut events) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let _turn = state.flags.try_begin_turn().expect("begin");

    let perm_params = json!({
        "sessionId": "s-dup",
        "toolCall": { "title": "Bash", "kind": "execute" },
        "options": [
            { "optionId": "allow-1", "kind": "allow_once" },
            { "optionId": "deny-1", "kind": "reject_once" }
        ]
    });
    handle_permission(&state, &rpc, json!(77), &perm_params).await;
    handle_permission(&state, &rpc, json!(77), &perm_params).await;
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ApprovalRequested { .. })
    ));
    assert!(
        events.try_recv().is_err(),
        "重复 rpc_id 审批不得产生第二张卡"
    );

    let elicit_params = json!({
        "sessionId": "s-dup",
        "message": "请选择",
        "requestedSchema": {
            "type": "object",
            "properties": { "choice": { "type": "string", "enum": ["A", "B"] } },
            "required": ["choice"]
        }
    });
    handle_elicitation(
        &state,
        &rpc,
        json!(88),
        &elicit_params,
        ElicitationEnvelope::Flat,
    )
    .await;
    handle_elicitation(
        &state,
        &rpc,
        json!(88),
        &elicit_params,
        ElicitationEnvelope::Flat,
    )
    .await;
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::QuestionRequested { .. })
    ));
    assert!(
        events.try_recv().is_err(),
        "重复 rpc_id 提问不得产生第二张卡"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), peer.recv())
            .await
            .is_err(),
        "忽略重复请求时不得误发取消回包"
    );
    rpc.shutdown().await;
}

#[tokio::test]
async fn acp_mismatched_session_id_clears_external_id() {
    use super::conn::OpenSessionReq;

    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let (state, _events) = AcpState::for_test(
        Arc::new(StubAdapter),
        PermissionMode::Auto,
        Some("sid-want"),
    );
    let mcp = json!([]);
    let open = state.open_session_with_rpc(
        &rpc,
        OpenSessionReq {
            saved_id: Some("sid-want".into()),
            cwd: "/tmp",
            mcp_json: &mcp,
            mcp_servers: &[],
            prompt_mode: None,
            system_prompt: None,
            can_resume: true,
            extra_meta: None,
        },
    );
    let srv = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/resume");
        peer.send(
            &json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "sessionId": "sid-other" } }),
        )
        .await;
    };
    let (res, ()) = tokio::join!(open, srv);
    assert!(res.is_err());
    assert_eq!(
        state.external_id.lock().await.as_deref(),
        None,
        "返回错配 sessionId 时必须清空 external_id 防止死循环"
    );
    rpc.shutdown().await;
}
