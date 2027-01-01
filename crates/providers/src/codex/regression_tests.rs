//! Codex 适配器映射、错误归类、额度缓存、环境变量安全与流式边界回归单测。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ExternalMcpServer, ImageAttachment, PermissionMode};
use serde_json::json;

use super::conn::{CodexState, open_or_resume_thread};
use super::error_map::{classify_codex_error, parse_turn_completed_classified};
use super::launch::build_codex_launch;
use super::map::{build_turn_input, parse_model_list};
use super::quota::{CodexQuotaCache, finalize_codex_rpc_quota};
use super::session::CodexSession;
use super::stream::CodexTurnStream;
use super::tools::map_tool_completed_with_output;
use super::turn::classify_codex_failure;
use super::usage::CodexUsageTracker;
use crate::codex::fetch_all_codex_models;
use crate::test_support::duplex_rpc;
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

#[test]
fn error_map_handles_null_status_completed_with_error_blank_msg_multi_key_and_brace_noise() {
    // BUG-180: status=null 或 status="completed" 伴随 error 均判败。
    assert!(!parse_turn_completed_classified(&json!({ "turn": { "status": null } })).0);
    let (ok, _, err) = parse_turn_completed_classified(&json!({
        "turn": { "status": "completed", "error": { "message": "upstream boom" } }
    }));
    assert!(!ok);
    assert!(err.is_some());

    // BUG-428: 空白 error.message 不得短路 additionalDetails。
    let c1 = classify_codex_error(&json!({
        "message": "   ",
        "additionalDetails": "real cause detail"
    }));
    assert_eq!(c1.detail, "real cause detail");

    // BUG-851: 多键 codexErrorInfo 扫描全部值；前置 `{` 不得破坏嵌套 JSON 错误码解析。
    let c2 = classify_codex_error(&json!({
        "message": "failed",
        "codexErrorInfo": {
            "a_first": {},
            "z_http": { "httpStatusCode": 429 }
        }
    }));
    assert_eq!(c2.code, ErrorCode::RateLimited);

    let c3 = classify_codex_error(&json!({
        "message": "ctx {not-json} {\"error\":{\"code\":\"invalid_encrypted_content\"}}"
    }));
    assert!(c3.reset_thread);
}

#[test]
fn quota_invalidates_when_any_window_expires_and_marks_malformed_json_transient() {
    let cache = CodexQuotaCache::default();
    let now_ms = crate::quota::now_epoch_ms();
    // BUG-067: 5h 已过期但 7d 未过期时仍须使缓存失效，避免隐藏重置桶。
    let _ = finalize_codex_rpc_quota(
        &cache,
        Some(json!({ "account": { "type": "chatgpt", "planType": "pro" } })),
        Some(json!({
            "rateLimits": {
                "primary": { "usedPercent": 80.0, "windowDurationMins": 300, "resetsAt": (now_ms + 1_000) / 1000 },
                "secondary": { "usedPercent": 20.0, "windowDurationMins": 10080, "resetsAt": (now_ms + 86_400_000) / 1000 }
            }
        })),
        None,
    );
    assert!(cache.cached_snapshot(Duration::from_secs(30)).is_some());
    // BUG-183: 收到畸形 JSON（无 rateLimits/primary/secondary）必须标 transient_failure。
    let malformed = finalize_codex_rpc_quota(
        &cache,
        Some(json!({ "account": { "type": "chatgpt", "planType": "pro" } })),
        Some(json!({ "unexpected": 123 })),
        None,
    );
    assert!(malformed.transient_failure);
    assert!(malformed.checked_at.is_none());
}

#[test]
fn usage_launch_tools_models_images_and_stream_regressions() {
    // BUG-310 / BUG-856: 多步 last-only 累加；totalTokens=0 仍保留 input+output。
    let mut tracker = CodexUsageTracker::default();
    tracker.begin_turn();
    tracker.observe_turn(&json!({
        "tokenUsage": { "last": { "inputTokens": 100, "outputTokens": 20, "totalTokens": 0 } }
    }));
    tracker.observe_turn(&json!({
        "tokenUsage": { "last": { "inputTokens": 50, "cachedInputTokens": 80, "outputTokens": 10, "totalTokens": 10 } }
    }));
    let u = tracker.finish_turn().expect("summed usage");
    assert_eq!(u.input_tokens, 180);
    assert_eq!(u.output_tokens, 30);
    assert_eq!(u.total_tokens, 210);

    // BUG-308 / BUG-848: 拦截 XDG_*/TMPDIR/CLAUDECODE 与含 NUL 值。
    let launch = build_codex_launch(
        &[ExternalMcpServer {
            name: "s1".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![
                ("XDG_CONFIG_HOME".into(), "/tmp/x".into()),
                ("TMPDIR".into(), "/tmp/t".into()),
                ("CLAUDECODE".into(), "1".into()),
                ("BAD_NUL".into(), "a\0b".into()),
                ("SAFE_VAR".into(), "ok".into()),
            ],
        }],
        None,
    )
    .expect("launch");
    assert_eq!(launch.extra_env, vec![("SAFE_VAR".into(), "ok".into())]);

    // BUG-313 / BUG-427: 非 MCP 工具带 error 判败；aggregatedOutput=null 不短路 error.message。
    let cmd_ev = map_tool_completed_with_output(
        &json!({
            "item": {
                "type": "commandExecution",
                "id": "cmd-1",
                "status": "completed",
                "aggregatedOutput": null,
                "error": { "message": "permission denied" }
            }
        }),
        None,
    );
    assert!(matches!(
        cmd_ev.as_slice(),
        [DriverEvent::ToolFinished { ok: false, output_summary, .. }] if output_summary == "permission denied"
    ));

    // BUG-543 / BUG-863: supportedReasoningEfforts 为空时 default_effort 必须为 None。
    let models = parse_model_list(&json!({
        "data": [{
            "id": "gpt-mini",
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": []
        }]
    }));
    assert_eq!(models[0].default_effort, None);

    // BUG-425: 过滤空图片、剥 data: 前缀与换行。
    let input_items = build_turn_input(&TurnInput {
        delivery_id: None,
        text: "hi".into(),
        images: vec![
            ImageAttachment {
                name: String::new(),
                mime_type: "image/png".into(),
                data_base64: "   ".into(),
            },
            ImageAttachment {
                name: String::new(),
                mime_type: String::new(),
                data_base64: "data:image/webp;base64,xx\nyy".into(),
            },
        ],
    });
    let arr = input_items.as_array().expect("items");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[1]["url"], "data:image/webp;base64,xxyy");

    // BUG-426: 缺失 item/started 的完成帧仍须封口草稿防跨工具回滚，且阻断迟到僵尸 ToolStarted。
    let mut stream = CodexTurnStream::default();
    let _ = stream.handle_stream_notification(
        "item/agentMessage/delta",
        &json!({ "itemId": "msg-1", "delta": "draft" }),
    );
    let _ = stream
        .on_item_completed(&json!({ "item": { "type": "commandExecution", "id": "t-late" } }));
    assert!(stream.on_error(&json!({ "willRetry": true })).is_empty());
    let (_, allow_zombie) =
        stream.on_item_started(&json!({ "item": { "type": "commandExecution", "id": "t-late" } }));
    assert!(!allow_zombie);
}

#[tokio::test]
async fn resume_429_does_not_fallback_model_list_partial_fails_and_stop_finishes_turn() {
    // BUG-060 / BUG-429: thread/resume 遇 429 拒绝必须上抛，不得回退 thread/start 销毁原线程。
    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let server = tokio::spawn(async move {
        let req = peer.recv().await;
        assert_eq!(req["method"], "thread/resume");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "error": { "code": -32000, "message": "HTTP 429 rate limit exceeded" }
        }))
        .await;
    });
    let err = open_or_resume_thread(
        &rpc,
        super::conn::OpenThreadReq {
            saved_id: Some("thr-keep".into()),
            cwd: ".",
            model: "default",
            policy: "never",
            developer_instructions: None,
            fast: false,
            mcp_servers: &[],
        },
    )
    .await
    .expect_err("429 不得回退新建线程");
    assert!(err.to_string().contains("429"));
    server.await.expect("server join");
    rpc.shutdown().await;

    // BUG-535: model/list 翻页中途失败返回空集合交由注册表保旧标 stale。
    let (rpc2, _inbound2, mut peer2) = duplex_rpc(4096);
    let server2 = tokio::spawn(async move {
        let r1 = peer2.recv().await;
        peer2
            .send(&json!({
                "jsonrpc": "2.0",
                "id": r1["id"],
                "result": { "data": [{ "id": "m1" }], "nextCursor": "p2" }
            }))
            .await;
        let r2 = peer2.recv().await;
        peer2
            .send(&json!({
                "jsonrpc": "2.0",
                "id": r2["id"],
                "error": { "code": -32000, "message": "page 2 failed" }
            }))
            .await;
    });
    let list = fetch_all_codex_models(&rpc2, Duration::from_secs(2)).await;
    assert!(list.is_empty(), "翻页失败不得返回残缺第 1 页");
    server2.await.expect("server2 join");
    rpc2.shutdown().await;

    // BUG-182 + BUG-430 + BUG-860: stop() 收尾活跃轮次；429 与 InvalidInput 不误归 ProviderUnavailable。
    let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (stopped_tx, _) = tokio::sync::watch::channel(false);
    let state = Arc::new(CodexState {
        bin: std::path::PathBuf::from("/bin/true"),
        cwd: std::env::temp_dir(),
        mcp_servers: Vec::new(),
        auto_compact_tokens: None,
        system_prompt: None,
        events,
        external_id: tokio::sync::Mutex::new(None),
        selection: tokio::sync::Mutex::new(crate::codex::conn::Selection {
            model: "default".into(),
            effort: None,
            fast: false,
        }),
        permission: tokio::sync::Mutex::new(PermissionMode::Ask),
        conn: crate::session_kit::ConnSlot::default(),
        ready_gate: tokio::sync::Mutex::new(()),
        approvals: crate::session_kit::PendingMap::default(),
        questions: crate::session_kit::PendingMap::default(),
        active_turn_id: tokio::sync::Mutex::new(None),
        start_gate: tokio::sync::Mutex::new(None),
        usage_tracker: tokio::sync::Mutex::new(CodexUsageTracker::default()),
        turn_stream: tokio::sync::Mutex::new(CodexTurnStream::default()),
        quota_cache: Arc::new(CodexQuotaCache::default()),
        flags: crate::session_kit::TurnFlags::default(),
        stopped_tx,
        compacting: std::sync::atomic::AtomicBool::new(false),
        cancel_grace_ms: std::sync::atomic::AtomicU64::new(5000),
    });
    let invalid_payload = classify_codex_failure(
        &state,
        None,
        &ProviderError::InvalidInput("MCP 环境变量冲突".into()),
        false,
        ErrorCode::ProviderUnavailable,
    )
    .await;
    assert_eq!(invalid_payload.code, ErrorCode::TurnFailed);
    let rate_payload = classify_codex_failure(
        &state,
        None,
        &ProviderError::Process("rate_limit_exceeded".into()),
        false,
        ErrorCode::ProviderUnavailable,
    )
    .await;
    assert_eq!(rate_payload.code, ErrorCode::RateLimited);

    let session = CodexSession {
        state: Arc::clone(&state),
    };
    let _t = state.flags.try_begin_turn().expect("begin");
    session.stop().await.expect("stop");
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
async fn codex_validates_open_and_set_model_keeps_selection_on_failure_and_resets_sticky_override()
{
    let base_spec = |thinking: bool, context_tier: Option<&str>, effort: Option<&str>| {
        crate::traits::SessionLaunchSpec {
            cwd: std::env::temp_dir(),
            model: "default".into(),
            effort: effort.map(str::to_owned),
            fast: false,
            thinking,
            context_tier: context_tier.map(str::to_owned),
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: Vec::new(),
            auto_compact: None,
            claude_cache_ttl: None,
            system_prompt: None,
        }
    };
    for (t, tier, eff) in [
        (true, None, None),
        (false, Some("1m"), None),
        (false, None, Some("ultra")),
    ] {
        let err = CodexSession::open(
            std::path::PathBuf::from("/bin/true"),
            base_spec(t, tier, eff),
            Arc::new(CodexQuotaCache::default()),
        )
        .err()
        .expect("CodexSession::open 必须拒绝非法参数");
        assert!(matches!(err, ProviderError::InvalidInput(_)));
    }

    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t-opt").await;
    assert!(matches!(
        session.set_model("default", None, false, true, None).await,
        Err(ProviderError::InvalidInput(_))
    ));

    session
        .set_model("model-a", Some("medium"), false, false, None)
        .await
        .expect("原模型");
    // 更新被拒后，下一轮仍须完整使用原配置。
    let call = session.set_model("gpt-5", Some("high"), true, false, None);
    let srv = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "thread/settings/update");
        peer.send(
            &json!({ "id": req["id"], "error": { "code": -32000, "message": "fast unsupported" } }),
        )
        .await;
    };
    let (res, ()) = tokio::join!(call, srv);
    assert!(res.is_err());
    assert!(!session.state.selection.lock().await.fast);

    session
        .send_turn(TurnInput::text("继续"))
        .await
        .expect("发送");
    let start = peer.recv().await;
    assert_eq!(start["method"], "turn/start");
    assert_eq!(start["params"]["model"], "model-a");
    assert_eq!(start["params"]["effort"], "medium");
    assert_eq!(start["params"]["serviceTier"], "default");
    peer.send(&json!({"id":start["id"],"error":{"code":-32602,"message":"invalid input"}}))
        .await;
    assert!(matches!(
        crate::test_support::recv_event(&mut events).await,
        DriverEvent::TurnFinished { .. }
    ));

    // 持久线程曾应用显式 model/effort 后切回 default/None 时，空闲即拆链防沿用旧覆盖。
    let live = session.state.conn.get().await.expect("live");
    live.record_override(Some("gpt-5".into()), Some("high".into()))
        .await;
    assert!(live.needs_reset_for("default", None).await);
    session
        .set_model("default", None, false, false, None)
        .await
        .expect("reset default");
    assert!(session.state.conn.get().await.is_none());
}

#[tokio::test]
async fn codex_respond_approval_and_question_reject_cancelled_or_stale_turn() {
    use crate::codex::conn::{PendingApproval, PendingQuestion};
    use crate::codex::elicitation::CodexApprovalKind;
    use mesh_protocol::ApprovalDecision;

    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t-stale").await;
    let live = session.state.conn.get().await.expect("live");
    let t1 = session.begin_turn_state().await.expect("t1");
    let approval_id = session
        .state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                rpc: Arc::clone(&live.rpc),
                rpc_id: json!(101),
                kind: CodexApprovalKind::Standard,
                turn_gen: t1,
            },
        )
        .await
        .expect("insert approval");
    let question_id = session
        .state
        .questions
        .insert_if(
            || true,
            PendingQuestion {
                rpc: Arc::clone(&live.rpc),
                rpc_id: json!(102),
                question: crate::question::parse_question_or_prompt(
                    &serde_json::json!({"prompt":"q1"}),
                    None,
                )
                .expect("prompt"),
                turn_gen: t1,
            },
        )
        .await
        .expect("insert question");

    // 模拟轮次被取消后并发用户点击审批/回答：严禁向子进程下发 accept/答案，必须回 cancel 并报错。
    session.state.flags.mark_cancelled();
    assert!(
        session
            .respond_approval(&approval_id, ApprovalDecision::Allow)
            .await
            .is_err()
    );
    let r1 = peer.recv().await;
    assert_eq!(r1["id"], 101);
    assert_eq!(r1["result"], json!({ "decision": "cancel" }));

    assert!(
        session
            .respond_question(&question_id, &[crate::question::answer("q-0", &[], "yes")])
            .await
            .is_err()
    );
    let r2 = peer.recv().await;
    assert_eq!(r2["id"], 102);
    assert_eq!(r2["result"], json!({ "answers": {} }));
}

#[tokio::test]
async fn codex_unifies_numeric_tool_id_and_pairs_anonymous_tools_fifo() {
    use crate::codex::routing::route_notification;

    let (session, mut events, _peer) = CodexSession::setup_duplex_for_test("t-tools").await;
    let live = session.state.conn.get().await.expect("live");
    let turn_gen = session.begin_turn_state().await.expect("begin");
    assert!(
        session
            .state
            .conn
            .bind_turn(&live, &session.state.flags, turn_gen)
            .await
            .is_some()
    );
    *session.state.active_turn_id.lock().await = Some("turn-tools".into());

    // 1) 数值 tool ID 统一归一化为 "num:7"，支持输出增量回填与重复开始/完成去重。
    let num_start = json!({
        "threadId": "t-tools",
        "turnId": "turn-tools",
        "item": { "type": "commandExecution", "id": 7, "command": "echo hi" }
    });
    route_notification(
        &session.state,
        &live.rpc,
        "item/started".into(),
        num_start.clone(),
    )
    .await;
    route_notification(&session.state, &live.rpc, "item/started".into(), num_start).await;
    route_notification(
        &session.state,
        &live.rpc,
        "item/commandExecution/outputDelta".into(),
        json!({ "threadId": "t-tools", "turnId": "turn-tools", "itemId": 7, "delta": "hi\n" }),
    )
    .await;
    let num_done = json!({
        "threadId": "t-tools",
        "turnId": "turn-tools",
        "item": { "type": "commandExecution", "id": 7, "status": "completed" }
    });
    route_notification(
        &session.state,
        &live.rpc,
        "item/completed".into(),
        num_done.clone(),
    )
    .await;
    route_notification(&session.state, &live.rpc, "item/completed".into(), num_done).await;

    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ToolStarted { call_id, .. }) if call_id == "num:7"
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, ok: true, output_summary, .. })
            if call_id == "num:7" && output_summary.trim() == "hi"
    ));
    assert!(events.try_recv().is_err());

    // 2) 连续两个匿名工具（id 缺失）必须按 FIFO 顺序配对同一 call_id。
    for cmd in ["cmd-1", "cmd-2"] {
        route_notification(
            &session.state,
            &live.rpc,
            "item/started".into(),
            json!({
                "threadId": "t-tools",
                "turnId": "turn-tools",
                "item": { "type": "commandExecution", "command": cmd }
            }),
        )
        .await;
    }
    for out in ["out-1", "out-2"] {
        route_notification(
            &session.state,
            &live.rpc,
            "item/completed".into(),
            json!({
                "threadId": "t-tools",
                "turnId": "turn-tools",
                "item": { "type": "commandExecution", "status": "completed", "aggregatedOutput": out }
            }),
        )
        .await;
    }
    let DriverEvent::ToolStarted { call_id: s1, .. } = events.try_recv().expect("s1") else {
        panic!("expected ToolStarted 1");
    };
    let DriverEvent::ToolStarted { call_id: s2, .. } = events.try_recv().expect("s2") else {
        panic!("expected ToolStarted 2");
    };
    assert_ne!(s1, s2);
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, output_summary, .. })
            if call_id == s1 && output_summary == "out-1"
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ToolFinished { call_id, output_summary, .. })
            if call_id == s2 && output_summary == "out-2"
    ));
}

#[tokio::test]
async fn codex_set_model_checks_liveness_and_serializes_prev_fast_inside_lock() {
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t-fast").await;
    let session = Arc::new(session);

    // t1 切 fast=true 失败回滚为 false，排在后面的 t2(fast=false) 进锁后应读到 prev_fast=false 不发多余 RPC。
    let s1 = Arc::clone(&session);
    let t1 = tokio::spawn(async move { s1.set_model("default", None, true, false, None).await });
    let req1 = peer.recv().await;
    assert_eq!(req1["method"], "thread/settings/update");
    assert_eq!(req1["params"]["serviceTier"], "fast");

    let s2 = Arc::clone(&session);
    let t2 = tokio::spawn(async move { s2.set_model("default", None, false, false, None).await });
    tokio::task::yield_now().await;

    peer.send(&json!({ "id": req1["id"], "error": { "code": -32000, "message": "denied" } }))
        .await;
    assert!(t1.await.expect("t1 join").is_err());
    assert!(t2.await.expect("t2 join").is_ok());
    assert!(!session.state.selection.lock().await.fast);

    // stop() 后调用 set_model 必须被锁内 ensure_running 拒绝且不修改 fast。
    session.stop().await.expect("stop");
    assert!(
        session
            .set_model("default", None, true, false, None)
            .await
            .is_err()
    );
    assert!(!session.state.selection.lock().await.fast);
}
