//! v0.8.50 回归测试（控制参数、附件校验、审批去重、resume 回退、BrokenPipe 排空与模型回滚）。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ImageAttachment, PermissionMode};
use serde_json::json;

use super::conn::ClaudeState;
use super::control::{
    CONTROL_ERROR_PREFIX, ClaudeLaunchArgs, EXIT_REASON_PREFIX, build_claude_args_with_options,
    build_user_frame, is_question_tool, resume_session_missing, sanitize_image_attachment,
};
use super::pump::handle_inbound_message;
use super::session::ClaudeSession;
use super::{validate_claude_auto_compact, validate_claude_tier_and_effort};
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
    state.model_state.lock().await.mark_current_target_good();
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
            state
                .reconcile_live_selection(&ch, "unknown-m", None, false, false)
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

    // V50-740：活跃轮延迟 set_model 在下轮 ensure_channel 被拒后回滚 model_state。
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
    assert_eq!(state.model_state.lock().await.model, "sonnet");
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
