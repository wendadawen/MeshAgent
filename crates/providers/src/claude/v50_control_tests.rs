//! v0.8.50 回归测试（控制参数、附件校验、审批去重、resume 回退、BrokenPipe 排空与模型回滚）。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ImageAttachment, PermissionMode};
use serde_json::json;

use super::conn::{ClaudeState, ModelTarget};
use super::control::{
    CONTROL_ERROR_PREFIX, ClaudeLaunchArgs, EXIT_REASON_PREFIX, build_claude_args_with_options,
    build_user_frame, is_question_tool, resume_session_missing,
};
use super::pump::handle_inbound_message;
use super::session::ClaudeSession;
use super::{validate_claude_auto_compact, validate_claude_tier_and_effort};
use crate::session_kit::sanitize_image_attachment;
use crate::test_support::duplex_ndjson;
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

#[test]
fn v50_068_069_238_367_377_control_and_attachment_validation() {
    // V50-068：大小写不敏感识别提问工具。
    assert!(is_question_tool("askuserquestion"));
    assert!(is_question_tool("ASKQUESTION"));
    assert!(!is_question_tool("Bash"));

    // V50-069 & V50-238：拒绝 mcp_config_path 控制字符与 auto_compact_tokens="0"。
    assert!(
        build_claude_args_with_options(&ClaudeLaunchArgs {
            mcp_config_path: Some("/tmp/mcp.json\n--evil"),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        build_claude_args_with_options(&ClaudeLaunchArgs {
            auto_compact_tokens: Some("0"),
            ..Default::default()
        })
        .is_err()
    );

    // V50-238 & V50-367：图片附件白名单、CRLF 拒收、无逗号 data URI 拒收、非法 base64 拒收与 jpg 归一。
    assert!(sanitize_image_attachment("", "data:text/html;base64,YWJj").is_none());
    assert!(sanitize_image_attachment("image/svg+xml", "YWJj").is_none());
    assert!(sanitize_image_attachment("image/png\r\nX-Inject: 1", "YWJj").is_none());
    assert!(sanitize_image_attachment("image/png", "not!base64").is_none());
    assert!(sanitize_image_attachment("", "data:image/png").is_none());
    assert_eq!(
        sanitize_image_attachment("image/jpg", "YWJj"),
        Some(("image/jpeg".to_owned(), "YWJj".to_owned()))
    );
    let mut input = TurnInput::text("hi");
    input.images = (0..20)
        .map(|i| ImageAttachment {
            name: format!("img-{i}.png"),
            mime_type: "image/png".into(),
            data_base64: "YWJj".into(),
        })
        .collect();
    let frame = build_user_frame(&input);
    let image_count = frame["message"]["content"]
        .as_array()
        .expect("blocks")
        .iter()
        .filter(|b| b["type"] == "image")
        .count();
    assert_eq!(image_count, 16);

    // V50-377：未知 context_tier、非法 effort="turbo" 与越界 auto_compact。
    assert!(validate_claude_tier_and_effort(Some("500k"), None).is_err());
    assert!(validate_claude_tier_and_effort(None, Some("turbo")).is_err());
    assert!(validate_claude_tier_and_effort(Some("1m"), Some("high")).is_ok());
    assert!(validate_claude_auto_compact(Some("0")).is_err());
    assert!(validate_claude_auto_compact(Some("50k")).is_err());
    assert!(validate_claude_auto_compact(Some("85%")).is_ok());
}

#[test]
fn v50_737_and_739_resume_missing_covers_control_error_and_corrupt_jsonl() {
    assert!(resume_session_missing(&ProviderError::Process(format!(
        "{CONTROL_ERROR_PREFIX}: No conversation found with session ID: s1"
    ))));
    assert!(resume_session_missing(&ProviderError::Process(format!(
        "{EXIT_REASON_PREFIX}退出: Failed to load conversation history: corrupt jsonl"
    ))));
    assert!(!resume_session_missing(&ProviderError::Process(
        "网络超时".into()
    )));
}

#[tokio::test]
async fn v50_738_duplicate_control_request_id_emits_single_approval() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Ask, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .send_turn(TurnInput::text("go"))
        .await
        .expect("send");
    assert_eq!(peer.recv().await["type"], "user");

    let req = json!({
        "type": "control_request",
        "request_id": "dup-req-1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    });
    handle_inbound_message(&state, &ch, &req).await;
    handle_inbound_message(&state, &ch, &req).await;

    let first = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("recv")
        .expect("ev");
    assert!(matches!(first, DriverEvent::ApprovalRequested { .. }));
    assert!(
        events.try_recv().is_err(),
        "重复 request_id 不得产生第二张审批卡"
    );
}

#[tokio::test]
async fn v50_740_and_743_set_model_validation_and_rejection_rollback() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));

    // V50-743：空闲态非法 `-` 前缀直接拒绝且不杀健康进程。
    assert!(
        session
            .set_model("--evil", None, false, false, None)
            .await
            .is_err()
    );
    assert!(state.channel.get_alive().await.is_some());

    // V50-743：远端明确拒绝 set_model 时复原 applied_model。
    let set_task = tokio::spawn({
        let state = Arc::clone(&state);
        let ch = Arc::clone(&ch);
        async move {
            let target = ModelTarget {
                model: "unknown-m".into(),
                context_tier: None,
                effort: None,
                fast: false,
                thinking: false,
            };
            state
                .reconcile_live_selection(&ch, "unknown-m", &target)
                .await
        }
    });
    let ctrl = peer.recv().await;
    let req_id = ctrl["request_id"].as_str().expect("req_id").to_owned();
    handle_inbound_message(
        &state,
        &ch,
        &json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": req_id, "error": "unknown model" }
        }),
    )
    .await;
    assert!(set_task.await.expect("join").is_err());
    assert_eq!(
        state.model_state.lock().await.applied_model.as_deref(),
        Some("sonnet")
    );

    // 活跃轮已确认的新目标在首次应用失败后仍须重试。
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert!(
        session
            .set_model("bad-deferred", None, false, false, None)
            .await
            .is_ok()
    );
    state.finish_turn(turn_gen, true, false, None, None).await;
    let ensure_task = tokio::spawn({
        let state = Arc::clone(&state);
        async move { state.ensure_channel().await }
    });
    let ctrl2 = peer.recv().await;
    let req_id2 = ctrl2["request_id"].as_str().expect("req_id2").to_owned();
    handle_inbound_message(
        &state,
        &ch,
        &json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": req_id2, "error": "unknown model" }
        }),
    )
    .await;
    assert!(ensure_task.await.expect("join2").is_err());
    assert_eq!(state.model_state.lock().await.model, "bad-deferred");
    let retry = tokio::spawn({
        let state = Arc::clone(&state);
        async move { state.ensure_channel().await }
    });
    let ctrl = peer.recv().await;
    assert_eq!(ctrl["request"]["model"], "bad-deferred");
    handle_inbound_message(&state,&ch,&json!({"type":"control_response","response":{"subtype":"success","request_id":ctrl["request_id"]}})).await;
    assert!(retry.await.expect("重试").is_ok());
    assert_eq!(
        state.model_state.lock().await.applied_model.as_deref(),
        Some("bad-deferred")
    );
}

#[tokio::test]
async fn v50_986_send_turn_broken_pipe_waits_for_structured_429_result() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let ((w, r), (mut peer_w, peer_r)) = (tokio::io::duplex(64), tokio::io::duplex(512));
    // 立即关闭 stdin 读端制造 BrokenPipe，保持 stdout 可写尾帧。
    drop(r);
    let (ch, mut rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(w, peer_r);
    let ch = Arc::new(ch);
    state.channel.set(Arc::clone(&ch)).await;

    let state_pump = Arc::clone(&state);
    let ch_pump = Arc::clone(&ch);
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            handle_inbound_message(&state_pump, &ch_pump, &msg).await;
        }
    });

    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .send_turn(TurnInput::text("hi"))
        .await
        .expect("send");
    state.wait_sent_turn_nonzero().await;

    use tokio::io::AsyncWriteExt;
    peer_w
        .write_all(b"{\"type\":\"result\",\"api_error_status\":429,\"result\":\"ok\"}\n")
        .await
        .expect("write 429");
    peer_w.shutdown().await.expect("shutdown peer_w");

    let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("finish timeout")
        .expect("finish ev");
    assert!(
        matches!(
            ev,
            DriverEvent::TurnFinished { ok: false, error: Some(ref err), .. }
                if err.code == ErrorCode::RateLimited
        ),
        "应等待并分类尾部 429 错误帧，实得: {ev:?}"
    );
}

#[tokio::test]
async fn handle_control_request_releases_in_flight_ids_on_auto_allow_and_bad_question() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert!(
        state
            .channel
            .bind_turn(&ch, &state.flags, turn_gen)
            .await
            .is_some()
    );
    *state.sent_turn.lock().await = turn_gen;

    // 1) Auto 自动放行分支：回包后必须释放 request_id，同轮再次收到相同 id 仍可正常回包。
    let auto_req = json!({
        "type": "control_request",
        "request_id": "req-auto-1",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    });
    handle_inbound_message(&state, &ch, &auto_req).await;
    let r1 = peer.recv().await;
    assert_eq!(r1["response"]["request_id"], "req-auto-1");
    assert_eq!(r1["response"]["response"]["behavior"], "allow");
    assert!(state.in_flight_control_ids.lock().unwrap().is_empty());

    handle_inbound_message(&state, &ch, &auto_req).await;
    let r2 = peer.recv().await;
    assert_eq!(r2["response"]["request_id"], "req-auto-1");

    // 2) 畸形 AskUserQuestion 拒绝分支：回包后同样必须释放 request_id。
    let bad_q = json!({
        "type": "control_request",
        "request_id": "req-q-1",
        "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": {} }
    });
    handle_inbound_message(&state, &ch, &bad_q).await;
    let q1 = peer.recv().await;
    assert_eq!(q1["response"]["request_id"], "req-q-1");
    assert_eq!(q1["response"]["response"]["behavior"], "deny");
    assert!(state.in_flight_control_ids.lock().unwrap().is_empty());

    handle_inbound_message(&state, &ch, &bad_q).await;
    let q2 = peer.recv().await;
    assert_eq!(q2["response"]["request_id"], "req-q-1");
    ch.shutdown().await;
}

#[test]
fn resume_session_missing_blocks_transient_and_auth_and_sanitize_image_utf8_safe() {
    use crate::claude::control::{EXIT_REASON_PREFIX, RESULT_ERROR_PREFIX, resume_session_missing};
    use crate::session_kit::sanitize_image_attachment;

    for msg in [
        format!("{RESULT_ERROR_PREFIX}: 429 session not found due to rate limit"),
        format!("{EXIT_REASON_PREFIX}退出: 401 unauthorized session not found"),
        format!("{RESULT_ERROR_PREFIX}: 403 forbidden failed to load session"),
        format!("{RESULT_ERROR_PREFIX}: 529 overloaded session not found"),
        format!("{RESULT_ERROR_PREFIX}: 503 timed out failed to load session"),
        format!("{EXIT_REASON_PREFIX}退出: econnreset no conversation found"),
    ] {
        assert!(
            !resume_session_missing(&ProviderError::Process(msg.clone())),
            "瞬态/鉴权错误不得误清空 external_id: {msg}"
        );
    }
    assert!(resume_session_missing(&ProviderError::Process(format!(
        "{RESULT_ERROR_PREFIX}: No conversation found with session id s1"
    ))));

    for bad in ["dataé", "中文数据", "你好世界,"] {
        assert!(
            sanitize_image_attachment("image/png", bad).is_none(),
            "多字节非 base64 不得 panic 且应拒绝: {bad}"
        );
    }
    assert_eq!(
        sanitize_image_attachment("", "data:image/jpg;base64,iVBORw0KGgo="),
        Some(("image/jpeg".into(), "iVBORw0KGgo=".into()))
    );
    assert_eq!(
        sanitize_image_attachment("image/jpeg", "data:image/jpg;BASE64,iVBORw0KGgo="),
        Some(("image/jpeg".into(), "iVBORw0KGgo=".into()))
    );
    for bad_uri in [
        ("image/png", "data:image/png,iVBORw0KGgo="),
        ("image/png", "data:image/png;notbase64,iVBORw0KGgo="),
        ("image/png", "data:image/png;base64;notbase64,iVBORw0KGgo="),
        ("image/png", "data:image/png;foo\r\nbar;base64,iVBORw0KGgo="),
        ("image/png", "data:image/png;base64 ,iVBORw0KGgo="),
        ("image/png", "data:image/svg+xml;base64,iVBORw0KGgo="),
        ("image/png", "data:image/jpeg;base64,iVBORw0KGgo="),
        (
            "image/png",
            "data:image/png;charset=utf-8;charset=us-ascii;base64,iVBORw0KGgo=",
        ),
        ("", "data:;base64,iVBORw0KGgo="),
    ] {
        assert!(
            sanitize_image_attachment(bad_uri.0, bad_uri.1).is_none(),
            "非法 data URI 必须拒绝: {bad_uri:?}"
        );
    }
    assert_eq!(
        sanitize_image_attachment(
            "image/png",
            "data:image/png;charset=utf-8;base64,iVBORw0KGgo="
        ),
        Some(("image/png".into(), "iVBORw0KGgo=".into()))
    );
}

#[test]
fn pending_tool_blocks_preserve_old_on_overflow_and_tracker_caps_anon_started() {
    use crate::claude::stream::{MAX_TRACKED_ITEMS, PendingToolBlocks};
    use crate::claude::usage::ClaudeToolTracker;

    let mut pending = PendingToolBlocks::default();
    let keep = json!({ "type": "tool_use", "id": "k1", "name": "Read" });
    pending.insert(0, &keep);
    let before_bytes = pending.total_bytes();
    let huge = json!({ "type": "tool_use", "id": "k1", "pad": "z".repeat(4 * 1024 * 1024 + 32) });
    pending.insert(0, &huge);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.total_bytes(), before_bytes);
    assert_eq!(pending.take_block(0).expect("保留旧块")["id"], "k1");

    // 显式撞名 claude-tool-1 后再到达匿名工具，须跳过已占用 ID 分配 claude-tool-2，且双向终态同步清理 anon_started。
    let mut collide = ClaudeToolTracker::default();
    assert!(
        collide
            .record_started(&json!({ "type": "tool_use", "id": "claude-tool-1", "name": "Read" }))
            .is_some()
    );
    let anon_ev = collide
        .record_started(&json!({ "type": "tool_use", "name": "Read" }))
        .expect("匿名工具应避让 claude-tool-1");
    assert!(matches!(
        anon_ev,
        DriverEvent::ToolStarted { ref call_id, .. } if call_id == "claude-tool-2"
    ));
    assert_eq!(collide.anon_started_len(), 1);
    let explicit_done = collide.collect_user_results(
        &json!({ "message": { "content": [{ "type": "tool_result", "tool_use_id": "claude-tool-1", "content": "ok1" }] } }),
        false,
        || {},
    );
    assert_eq!(explicit_done.len(), 1);
    assert_eq!(collide.anon_started_len(), 1);
    let anon_done = collide.collect_user_results(
        &json!({ "message": { "content": [{ "type": "tool_result", "content": "ok2" }] } }),
        false,
        || {},
    );
    assert!(matches!(
        anon_done.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, .. }] if call_id == "claude-tool-2"
    ));
    assert_eq!(collide.anon_started_len(), 0);

    let mut tracker = ClaudeToolTracker::default();
    for _ in 0..(MAX_TRACKED_ITEMS + 10) {
        let _ = tracker.record_started(&json!({ "type": "tool_use", "name": "Read" }));
    }
    assert_eq!(tracker.anon_started_len(), MAX_TRACKED_ITEMS);
}

#[test]
fn parses_approval_and_question_control_requests() {
    use crate::claude::control::{
        build_permission_response, parse_control_approval, parse_control_question,
    };
    use mesh_protocol::ApprovalDecision;

    let req = json!({
        "type": "control_request",
        "request_id": "req-42",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": { "command": "rm -rf /tmp/demo" },
            "decision_reason": "destructive shell command"
        }
    });
    let parsed = parse_control_approval(&req).expect("should parse approval");
    assert_eq!(parsed.tool_name, "Bash");
    let allow = build_permission_response(
        &parsed.request_id,
        ApprovalDecision::Allow,
        &parsed.input,
        false,
    );
    assert_eq!(allow["response"]["response"]["behavior"], "allow");

    let q = json!({
        "type": "control_request",
        "request_id": "q-1",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "AskUserQuestion",
            "input": {
                "questions": [{ "question": "选择方案？", "options": [{ "label": "A" }, { "label": "B" }] }]
            }
        }
    });
    let parsed_q = parse_control_question(&q).expect("should parse question");
    assert_eq!(parsed_q.parsed.items.len(), 1);
    assert_eq!(parsed_q.parsed.items[0].prompt, "选择方案？");
    assert_eq!(parsed_q.parsed.items[0].options.len(), 2);

    // 兼容顶层 `question` 字段；无法解析的提问工具绝不降级成普通工具审批。
    let top_q = json!({
        "type": "control_request",
        "request_id": "q-2",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "AskUserQuestion",
            "input": { "question": "确认继续？", "options": [{ "label": "继续" }] }
        }
    });
    let parsed_top = parse_control_question(&top_q).expect("should parse top-level question");
    assert_eq!(parsed_top.parsed.items[0].prompt, "确认继续？");
    assert_eq!(parsed_top.parsed.items[0].options.len(), 1);

    let broken_q = json!({
        "type": "control_request",
        "request_id": "q-3",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "AskQuestion",
            "input": {}
        }
    });
    assert!(parse_control_question(&broken_q).is_none());
    assert!(parse_control_approval(&broken_q).is_none());
}

#[test]
fn claude_args_use_equals_form_and_reject_dash_prefixed_injection() {
    use crate::claude::control::{ClaudeLaunchArgs, build_claude_args_with_options};

    let ok = build_claude_args_with_options(&ClaudeLaunchArgs {
        resume_id: Some("sid-123"),
        model: "opus[1m]",
        effort: Some("high"),
        mcp_config_path: Some("/tmp/mcp.json"),
        auto_compact_tokens: Some("200000"),
        cache_ttl: None,
        system_prompt: Some("- markdown bullet rule"),
        fast: false,
        thinking: false,
    })
    .expect("合法参数应生成成功");
    assert!(ok.iter().any(|a| a == "--resume=sid-123"));
    assert!(ok.iter().any(|a| a == "--model=opus[1m]"));
    assert!(ok.iter().any(|a| a == "--effort=high"));
    assert!(ok.iter().any(|a| a == "--autocompact=200000"));
    assert!(ok.iter().any(|a| a == "--mcp-config=/tmp/mcp.json"));
    assert!(
        ok.iter()
            .any(|a| a == "--append-system-prompt=- markdown bullet rule")
    );

    for bad in [
        ClaudeLaunchArgs {
            model: "--dangerously-skip-permissions",
            ..Default::default()
        },
        ClaudeLaunchArgs {
            model: "sonnet --extra",
            ..Default::default()
        },
        ClaudeLaunchArgs {
            model: "sonnet",
            effort: Some("-x"),
            ..Default::default()
        },
        ClaudeLaunchArgs {
            model: "sonnet",
            resume_id: Some("--mcp-config=/evil.json"),
            ..Default::default()
        },
        ClaudeLaunchArgs {
            model: "sonnet",
            auto_compact_tokens: Some("-100"),
            ..Default::default()
        },
    ] {
        let err = build_claude_args_with_options(&bad).expect_err("非法注入参数必须拒绝");
        assert!(matches!(err, ProviderError::InvalidInput(_)));
    }
}
