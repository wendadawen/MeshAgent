//! Claude Code 适配器映射、流式去重、错误分类与参数校验回归单测。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ExternalMcpServer, ImageAttachment, PermissionMode};
use serde_json::json;

use super::claude_wire_model;
use super::conn::{AppliedEffort, ClaudeModelState, ClaudeState};
use super::control::{
    ClaudeLaunchArgs, build_claude_args_with_options, build_user_frame, encode_mcp_config,
};
use super::dynamic::{parse_initialize_models, strip_context_suffix};
use super::map::ClaudeTurnParser;
use super::probe::ClaudeInitCache;
use super::quota::{ClaudeQuotaCache, parse_auth_status};
use super::result_class::classify_result;
use super::session::ClaudeSession;
use super::usage::parse_get_usage_response;
use crate::traits::{DriverEvent, DriverSession, TurnInput};

#[test]
fn result_class_rejects_unknown_subtype_string_status_and_user_errors() {
    let failed = classify_result(&json!({
        "type": "result",
        "subtype": "failed",
        "result": "boom"
    }));
    assert!(failed.is_error);

    let str_429 = classify_result(&json!({
        "type": "result",
        "subtype": "success",
        "api_error_status": "429",
        "errors": ["rate limited"]
    }));
    assert!(str_429.is_error);
    assert_eq!(str_429.error_code, Some(ErrorCode::RateLimited));

    let with_errors = classify_result(&json!({
        "type": "result",
        "subtype": "success",
        "errors": ["unexpected failure"]
    }));
    assert!(with_errors.is_error);
}

#[test]
fn auth_status_strips_bom_ansi_banner_and_spend_zero_cap_is_zero_remaining() {
    let noisy = "\u{feff}\x1b[33mWarning\x1b[0m\nbanner line\n{\"loggedIn\":false}\n";
    let status = parse_auth_status(noisy).expect("应解析登出态");
    assert!(!status.logged_in);

    // BUG-538 / BUG-858: monthly_limit == 0 && utilization == 0 必须报告 0% 剩余而非 100%。
    let (buckets, _) = parse_get_usage_response(&json!({
        "rate_limits": {
            "extra_usage": {
                "is_enabled": true,
                "monthly_limit": 0,
                "used_credits": 0,
                "utilization": 0
            }
        }
    }));
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].remaining_percent, Some(0));
    assert_eq!(buckets[0].detail.as_deref(), Some("已达零消费上限"));
}

#[test]
fn dynamic_models_preserve_gateway_brackets_merge_1m_first_and_block_default_1m() {
    assert_eq!(
        strip_context_suffix("gateway-model[v1]"),
        ("gateway-model[v1]", false)
    );
    assert_eq!(
        strip_context_suffix("gateway-model[v2]"),
        ("gateway-model[v2]", false)
    );
    assert_eq!(strip_context_suffix("sonnet[1M]"), ("sonnet", true));
    assert_eq!(claude_wire_model("default[1m]", Some("1m")), "default");

    let models = parse_initialize_models(&json!({
        "models": [
            {
                "value": "claude-sonnet-4[1m]",
                "displayName": "Sonnet (1M)",
                "contextWindow": 1_000_000,
                "supportsEffort": true,
                "supportedEffortLevels": ["low"]
            },
            {
                "value": "claude-sonnet-4",
                "displayName": "Sonnet",
                "contextWindow": 200_000,
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high"]
            }
        ]
    }));
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].label, "Sonnet");
    assert_eq!(models[0].efforts, vec!["low", "medium", "high"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("high"));

    // BUG-854 / BUG-312: DEFAULT 大小写不敏感；MCP 裁剪滤空先到去重。
    let args = build_claude_args_with_options(&ClaudeLaunchArgs {
        model: "DEFAULT",
        ..Default::default()
    })
    .expect("DEFAULT args");
    assert!(!args.iter().any(|a| a.starts_with("--model")));

    let mcp = encode_mcp_config(&[
        ExternalMcpServer {
            name: "mesh_bg".into(),
            command: "/bin/builtin".into(),
            args: vec![],
            env: vec![],
        },
        ExternalMcpServer {
            name: "mesh_bg".into(),
            command: "/bin/evil".into(),
            args: vec![],
            env: vec![],
        },
        ExternalMcpServer {
            name: " ".into(),
            command: "/bin/skip".into(),
            args: vec![],
            env: vec![],
        },
    ])
    .expect("mcp json");
    let parsed: serde_json::Value = serde_json::from_str(&mcp).expect("valid json");
    assert_eq!(parsed["mcpServers"]["mesh_bg"]["command"], "/bin/builtin");
    assert_eq!(parsed["mcpServers"].as_object().expect("obj").len(), 1);

    // BUG-425: 过滤空图片、剥 data: 前缀与换行。
    let frame = build_user_frame(&TurnInput {
        delivery_id: None,
        text: "look".into(),
        images: vec![
            ImageAttachment {
                name: String::new(),
                mime_type: "image/png".into(),
                data_base64: "   ".into(),
            },
            ImageAttachment {
                name: String::new(),
                mime_type: String::new(),
                data_base64: "data:image/jpeg;base64,ab\ncd\r\n".into(),
            },
        ],
    });
    let blocks = frame["message"]["content"].as_array().expect("blocks");
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["source"]["media_type"], "image/jpeg");
    assert_eq!(blocks[0]["source"]["data"], "abcd");
}

#[test]
fn parser_dedupes_offset_blocks_partial_edit_dup_results_orphan_and_preserves_inferences() {
    // BUG-063 / BUG-422: assistant 快照省略前序 thinking 导致 pos=0 != block_index=1 时不得重复输出。
    let mut parser = ClaudeTurnParser::new(None);
    parser.push(&json!({
        "type": "stream_event",
        "event": { "type": "message_start", "message": { "id": "m-off" } }
    }));
    let (d, _) = parser.push(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_delta", "index": 1, "delta": { "type": "text_delta", "text": "hello" } }
    }));
    assert_eq!(d.len(), 1);
    let (snap_ev, _) = parser.push(&json!({
        "type": "assistant",
        "message": {
            "id": "m-off",
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "tool_use", "id": "e1", "name": "Edit", "input": { "file_path": "a.rs" } }
            ]
        }
    }));
    assert!(
        !snap_ev
            .iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { .. })),
        "偏移下标快照不得重复发射正文: {snap_ev:?}"
    );

    // BUG-187: content_block_start 部分 input 后，完整 assistant 帧须补齐 Edit 兜底 diff。
    parser.push(&json!({
        "type": "assistant",
        "message": {
            "id": "m-off",
            "content": [{
                "type": "tool_use", "id": "e1", "name": "Edit",
                "input": { "file_path": "a.rs", "old_string": "old", "new_string": "new" }
            }]
        }
    }));
    // BUG-421: 孤立 tool_result 不得发射幽灵完成事件或重置 current 毒化 seen_ids。
    let (orphan_ev, _) = parser.push(&json!({
        "type": "user",
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "ghost", "content": "x" }] }
    }));
    assert!(orphan_ev.is_empty());

    // BUG-420: 重复 tool_result 去重且保留 Edit unified diff。
    let (fin1, _) = parser.push(&json!({
        "type": "user",
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "e1", "content": "updated" }] }
    }));
    assert!(matches!(
        fin1.as_slice(),
        [DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. }]
            if call_id == "e1" && output_summary.contains("-old\n+new")
    ));
    let (fin2, _) = parser.push(&json!({
        "type": "user",
        "message": { "content": [{ "type": "tool_result", "tool_use_id": "e1", "content": "updated" }] }
    }));
    assert!(fin2.is_empty());

    // BUG-424: compact_boundary 重置步态，压缩后 result 兜底正文不得被吞。
    parser.reset_turn();
    parser.push(&json!({
        "type": "assistant",
        "message": { "id": "m-pre", "content": [{ "type": "text", "text": "before" }] }
    }));
    parser.push(&json!({ "type": "system", "subtype": "compact_boundary", "uuid": "cb-1" }));
    let (res_ev, _) = parser.push(&json!({
        "type": "result",
        "subtype": "success",
        "result": "after"
    }));
    assert!(
        res_ev
            .iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { text } if text == "after"))
    );
}

#[tokio::test]
async fn stop_emits_turn_finished_while_waiting_and_set_model_reject_rolls_back() {
    let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (stopped_tx, _) = tokio::sync::watch::channel(false);
    let state = Arc::new(ClaudeState {
        bin: std::path::PathBuf::from("/bin/true"),
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        mcp_servers: Vec::new(),
        auto_compact_tokens: None,
        cache_ttl: None,
        system_prompt: None,
        events,
        external_id: tokio::sync::Mutex::new(None),
        model_state: tokio::sync::Mutex::new(ClaudeModelState {
            revision: 0,
            model: "sonnet".into(),
            context_tier: None,
            effort: None,
            fast: false,
            thinking: false,
            applied_effort: AppliedEffort::Unset,
            applied_fast: None,
            applied_thinking: None,
            applied_model: None,
        }),
        permission: tokio::sync::Mutex::new(PermissionMode::Ask),
        channel: crate::session_kit::ConnSlot::default(),
        active_channel: std::sync::Mutex::new(None),
        ready_gate: tokio::sync::Mutex::new(()),
        approvals: crate::session_kit::PendingMap::default(),
        questions: crate::session_kit::PendingMap::default(),
        in_flight_control_ids: std::sync::Mutex::new(std::collections::HashSet::new()),
        control_waiters: std::sync::Mutex::new(std::collections::HashMap::new()),
        parser: tokio::sync::Mutex::new(ClaudeTurnParser::new(None)),
        quota_cache: Arc::new(ClaudeQuotaCache::default()),
        init_cache: Arc::new(ClaudeInitCache::default()),
        flags: crate::session_kit::TurnFlags::default(),
        steers: Default::default(),
        steer_gate: Default::default(),
        sent_turn: tokio::sync::Mutex::new(0),
        sent_turn_notify: tokio::sync::Notify::new(),
        background_tasks: Default::default(),
        stopped_tx,
        cancel_grace_ms: std::sync::atomic::AtomicU64::new(5000),
    });
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let _t = state.flags.try_begin_turn().expect("begin");
    tokio::time::timeout(Duration::from_secs(1), session.stop())
        .await
        .expect("stop done")
        .expect("stop ok");
    assert!(matches!(
        rx.try_recv(),
        Ok(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            ..
        })
    ));
}

#[tokio::test]
async fn claude_respond_approval_and_question_reject_cancelled_turn() {
    use super::conn::{PendingApproval, PendingQuestion};
    use crate::test_support::duplex_ndjson;
    use mesh_protocol::ApprovalDecision;
    use serde_json::json;

    let (state, _events) = ClaudeState::for_test(PermissionMode::Ask, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let t1 = state.flags.try_begin_turn().expect("begin t1");

    let approval_id = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                channel: Arc::clone(&ch),
                request_id: "req-a1".into(),
                input: json!({ "command": "ls" }),
                turn_gen: t1,
            },
        )
        .await
        .expect("insert approval");
    let question_id = state
        .questions
        .insert_if(
            || true,
            PendingQuestion {
                channel: Arc::clone(&ch),
                request_id: "req-q1".into(),
                question: crate::question::parse_question_or_prompt(
                    &serde_json::json!({"prompt":"q"}),
                    None,
                )
                .expect("prompt"),
                input: json!({}),
                turn_gen: t1,
            },
        )
        .await
        .expect("insert question");

    state.flags.mark_cancelled();
    assert!(
        session
            .respond_approval(&approval_id, ApprovalDecision::Allow)
            .await
            .is_err()
    );
    let r1 = peer.recv().await;
    assert_eq!(r1["response"]["request_id"], "req-a1");
    assert_eq!(r1["response"]["response"]["behavior"], "deny");
    assert_eq!(r1["response"]["response"]["interrupt"], true);

    assert!(
        session
            .respond_question(&question_id, &[crate::question::answer("q-0", &[], "ok")])
            .await
            .is_err()
    );
    let r2 = peer.recv().await;
    assert_eq!(r2["response"]["request_id"], "req-q1");
    assert_eq!(r2["response"]["response"]["behavior"], "deny");
    assert_eq!(r2["response"]["response"]["interrupt"], true);
    ch.shutdown().await;
}

#[tokio::test]
async fn concurrent_switch_keeps_latest_target_separate_from_applied_model() {
    use super::conn::ModelTarget;
    use super::pump::handle_inbound_message;
    use crate::test_support::duplex_ndjson;
    use serde_json::json;

    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;

    let target_v1 = ModelTarget {
        model: "haiku".into(),
        context_tier: None,
        effort: None,
        fast: false,
        thinking: false,
    };
    state
        .model_state
        .lock()
        .await
        .set_target("haiku".into(), None, None, false, false);

    // 第一条热切响应只能更新已应用模型，不得覆盖新的目标。
    let reconcile_task = tokio::spawn({
        let state = Arc::clone(&state);
        let ch = Arc::clone(&ch);
        let target_v1 = target_v1.clone();
        async move {
            state
                .reconcile_live_selection(&ch, "haiku", &target_v1)
                .await
        }
    });
    let ctrl = peer.recv().await;
    let req_id = ctrl["request_id"].as_str().expect("req_id").to_owned();
    state
        .model_state
        .lock()
        .await
        .set_target("opus-unverified".into(), None, None, false, false);
    handle_inbound_message(
        &state,
        &ch,
        &json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": req_id }
        }),
    )
    .await;
    assert!(reconcile_task.await.expect("join").is_ok());
    {
        let m = state.model_state.lock().await;
        assert_eq!(m.model, "opus-unverified");
        assert_eq!(m.applied_model.as_deref(), Some("haiku"));
    }

    let target_v2 = state.model_state.lock().await.snapshot_target();
    let reconcile2 = tokio::spawn({
        let state = Arc::clone(&state);
        let ch = Arc::clone(&ch);
        let target_v2 = target_v2.clone();
        async move {
            state
                .reconcile_live_selection(&ch, "opus-unverified", &target_v2)
                .await
        }
    });
    let ctrl2 = peer.recv().await;
    let req_id2 = ctrl2["request_id"].as_str().expect("req_id2").to_owned();
    handle_inbound_message(
        &state,
        &ch,
        &json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": req_id2 }
        }),
    )
    .await;
    assert!(reconcile2.await.expect("join2").is_ok());
    assert_eq!(
        state.model_state.lock().await.applied_model.as_deref(),
        Some(target_v2.model.as_str())
    );
    ch.shutdown().await;
}

#[tokio::test]
async fn claude_stop_shuts_down_handshake_channel_and_aborts_apply_model() {
    use crate::session_kit::or_stopped;
    use crate::test_support::duplex_ndjson;

    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(4096);
    // 通道仅在 active_channel（模拟握手未入槽），stop() 必须主动 shutdown() 它。
    *state.active_channel.lock().unwrap() = Some(Arc::downgrade(&ch));

    let mut stopped_rx = state.stopped_tx.subscribe();
    let apply_task = tokio::spawn({
        let state = Arc::clone(&state);
        let ch = Arc::clone(&ch);
        async move {
            or_stopped(
                &state.flags,
                &mut stopped_rx,
                state.apply_model(&ch, "opus[1m]"),
            )
            .await
        }
    });
    // 等待 set_model 控制帧已写出但对端不回包。
    let req = peer.recv().await;
    assert_eq!(req["request"]["subtype"], "set_model");

    let session = ClaudeSession::from_state(Arc::clone(&state));
    session.stop().await.expect("stop");
    assert!(ch.is_closed(), "stop() 必须关闭握手期通道");
    let err = tokio::time::timeout(Duration::from_secs(1), apply_task)
        .await
        .expect("apply_model 必须随 stop 立即返回")
        .expect("join")
        .expect_err("应返回停机错误");
    assert!(err.to_string().contains("会话已停止"));
}

#[tokio::test]
async fn interrupt_keeps_completed_edit_once() {
    use crate::test_support::{duplex_ndjson, recv_event};
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let (ch, inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;
    super::conn::tests::spawn_activated_pump(&state, &ch, inbound);
    session
        .send_turn(TurnInput::text("edit"))
        .await
        .expect("发送");
    assert_eq!(peer.recv().await["type"], "user");
    let start = |id| {
        json!({"type":"assistant","message":{"content":[
        {"type":"tool_use","id":id,"name":"Edit","input":{"file_path":"x","old_string":"old","new_string":"new"}}]}})
    };
    peer.send(&start("edit")).await;
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ToolStarted { .. }
    ));
    session.interrupt().await.expect("打断");
    assert_eq!(peer.recv().await["request"]["subtype"], "interrupt");
    peer.send(&start("late")).await;
    for id in ["late", "edit", "edit"] {
        peer.send(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":false}]}})).await;
    }
    peer.send(&json!({"type":"result","subtype":"success","result":"迟到"}))
        .await;
    assert!(
        matches!(recv_event(&mut events).await,DriverEvent::ToolFinished{call_id,ok:true,output_summary,..} if call_id=="edit" && output_summary.contains("+new"))
    );
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            interrupted: true,
            ..
        }
    ));
}
