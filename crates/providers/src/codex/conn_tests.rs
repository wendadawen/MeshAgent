//! Codex 连接层单元测试。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use mesh_protocol::PermissionMode;
use serde_json::json;
use tokio::sync::{Mutex, mpsc, watch};

use super::CodexState;
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::test_support::duplex_rpc;
use crate::traits::DriverEvent;

impl CodexState {
    pub(in crate::codex) fn for_test() -> (Self, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let (stopped_tx, _) = watch::channel(false);
        let state = Self {
            bin: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(None),
            selection: Mutex::new(crate::codex::conn::Selection {
                model: "default".into(),
                effort: None,
                fast: false,
            }),
            permission: Mutex::new(PermissionMode::Auto),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(None),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            quota_cache: Arc::new(CodexQuotaCache::default()),
            flags: TurnFlags::default(),
            stopped_tx,
            compacting: AtomicBool::new(false),
            cancel_grace_ms: AtomicU64::new(5_000),
        };
        (state, rx)
    }
}

impl crate::codex::session::CodexSession {
    pub(in crate::codex) async fn setup_duplex_for_test(
        thread_id: &str,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<DriverEvent>,
        crate::test_support::TestPeer,
    ) {
        let (state, events) = CodexState::for_test();
        Self::attach_duplex_for_test(state, events, thread_id).await
    }

    pub(in crate::codex) async fn attach_duplex_for_test(
        state: CodexState,
        events: mpsc::UnboundedReceiver<DriverEvent>,
        thread_id: &str,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<DriverEvent>,
        crate::test_support::TestPeer,
    ) {
        let (rpc, inbound, peer) = crate::test_support::duplex_rpc(8192);
        let state = Arc::new(state);
        tokio::spawn(crate::codex::inbound::pump_inbound(
            Arc::clone(&state),
            Arc::clone(&rpc),
            inbound,
        ));
        state
            .conn
            .set(Arc::new(super::LiveCodex {
                rpc,
                thread_id: thread_id.into(),
                applied_override: Mutex::new((None, None)),
            }))
            .await;
        (Self { state }, events, peer)
    }
}

#[tokio::test]
async fn finish_turn_resets_turn_stream_dedup_state() {
    let (state, _rx) = CodexState::for_test();
    *state.active_turn_id.lock().await = Some("t1".into());
    state.flags.set_active_for_test(true);
    let _ = state.turn_stream.lock().await.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "hi".into(),
    );
    // 模拟 interrupt 直接调 finish_turn（未收到 turn/completed）。
    state.finish_turn(0, false, true, None).await;
    // 下一轮非流式 item/completed 不得被上一轮残留状态误判为已流式输出。
    let completion = state
        .turn_stream
        .lock()
        .await
        .on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m1" } }));
    assert_eq!(completion, crate::codex::map::TextCompletion::Fresh);
}

#[tokio::test]
async fn handle_thread_closed_ignores_stale_conn_and_preserves_new_external_id() {
    let (state, mut rx) = CodexState::for_test();
    let (old_rpc, _in1, _p1) = duplex_rpc(1024);
    let (new_rpc, _in2, _p2) = duplex_rpc(1024);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&new_rpc),
            thread_id: "new-thread".into(),
            applied_override: Mutex::new((None, None)),
        }))
        .await;
    *state.external_id.lock().await = Some("new-thread".into());

    crate::codex::inbound::handle_thread_closed(&state, &old_rpc).await;
    assert_eq!(
        state.external_id.lock().await.as_deref(),
        Some("new-thread"),
        "旧连接的 thread/closed 绝不能清空新连接的 external_id"
    );
    assert!(state.conn.get_alive().await.is_some());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn turn_completed_reset_detaches_conn_before_finishing_turn() {
    let (state, mut rx) = CodexState::for_test();
    let (rpc, _inbound, _peer) = duplex_rpc(2048);

    let live = Arc::new(super::LiveCodex {
        rpc: Arc::clone(&rpc),
        thread_id: "t-broken".into(),
        applied_override: Mutex::new((None, None)),
    });
    state.conn.set(Arc::clone(&live)).await;
    *state.external_id.lock().await = Some("t-broken".into());
    let turn_gen = state.flags.try_begin_turn().expect("begin turn");
    assert!(
        state
            .conn
            .bind_turn(&live, &state.flags, turn_gen)
            .await
            .is_some()
    );
    *state.active_turn_id.lock().await = Some("turn-1".into());

    crate::codex::routing::route_notification(
        &state,
        &rpc,
        "turn/completed".into(),
        json!({
            "threadId": "t-broken",
            "turn": {
                "id": "turn-1",
                "status": "failed",
                "error": {
                    "message": "The encrypted content could not be verified.",
                    "codexErrorInfo": "invalid_encrypted_content"
                }
            }
        }),
    )
    .await;

    assert!(state.conn.get().await.is_none(), "失效连接必须已摘槽");
    assert!(state.external_id.lock().await.is_none());
    assert!(rpc.is_closed());
    let mut saw_reset = false;
    let mut saw_finished = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            DriverEvent::SessionReset { .. } => saw_reset = true,
            DriverEvent::TurnFinished { ok: false, .. } => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_reset && saw_finished);
}

#[tokio::test]
async fn early_notifications_overflow_replies_error_to_evicted_request() {
    let (state, _rx) = CodexState::for_test();
    let (rpc, _inbound, mut peer) = duplex_rpc(64 * 1024);

    let live = Arc::new(super::LiveCodex {
        rpc: Arc::clone(&rpc),
        thread_id: "t1".into(),
        applied_override: Mutex::new((None, None)),
    });
    state.conn.set(Arc::clone(&live)).await;
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert!(
        state
            .conn
            .bind_turn(&live, &state.flags, turn_gen)
            .await
            .is_some()
    );
    *state.start_gate.lock().await = Some(Default::default());

    // 推送超过 MAX_EARLY_FRAMES(128) 的反向请求，第 1 条应被驱逐并立即收到 -32603 错误回包。
    for idx in 1..=130 {
        crate::codex::routing::route_request(
            &state,
            &rpc,
            json!(idx),
            "item/commandExecution/requestApproval".into(),
            json!({ "threadId": "t1", "turnId": "turn-1" }),
        )
        .await;
    }
    let reply = peer.recv().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], -32603);
}

#[tokio::test]
async fn thread_closed_and_old_rpc_exit_preserve_new_turn_and_new_conn_pending() {
    use crate::codex::elicitation::CodexApprovalKind;
    let (state, mut rx) = CodexState::for_test();
    let (old_rpc, _in1, _p1) = duplex_rpc(2048);
    let (new_rpc, _in2, _p2) = duplex_rpc(2048);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&old_rpc),
            thread_id: "old-thread".into(),
            applied_override: Mutex::new((None, None)),
        }))
        .await;
    // 新轮 T2 尚未绑定到 old_rpc（模拟释锁窗口内开启的新轮）。
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    let _ = state.turn_stream.lock().await.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({ "itemId": "t2-item" }),
        "keep".into(),
    );
    let approval =
        |rpc: &Arc<crate::stdio::jsonrpc::JsonRpcClient>, id: u64| super::PendingApproval {
            rpc: Arc::clone(rpc),
            rpc_id: json!(id),
            kind: CodexApprovalKind::Standard,
            turn_gen: t2,
        };
    let _ = state
        .approvals
        .insert_if(|| true, approval(&old_rpc, 1))
        .await;
    let _ = state
        .approvals
        .insert_if(|| true, approval(&new_rpc, 2))
        .await;
    let _ = state
        .questions
        .insert_if(
            || true,
            super::PendingQuestion {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(3),
                question: crate::question::parse_question_or_prompt(
                    &serde_json::json!({"prompt":"q"}),
                    None,
                )
                .expect("prompt"),
                turn_gen: t2,
            },
        )
        .await;

    crate::codex::inbound::handle_thread_closed(&state, &old_rpc).await;
    assert!(state.flags.running(t2), "thread/closed 绝不能误杀未绑定 T2");
    assert!(
        matches!(
            state
                .turn_stream
                .lock()
                .await
                .on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "t2-item" } })),
            crate::codex::map::TextCompletion::Streamed { .. }
        ),
        "不得清空活跃新轮 T2 的流式去重状态"
    );
    crate::test_support::assert_drained_count(
        &state.approvals,
        1,
        |a| Arc::ptr_eq(&a.rpc, &new_rpc),
        "新连接审批不得被误撤",
    )
    .await;
    crate::test_support::assert_drained_count(
        &state.questions,
        1,
        |q| Arc::ptr_eq(&q.rpc, &new_rpc),
        "新连接提问不得被误撤",
    )
    .await;
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}

#[tokio::test]
async fn codex_pump_closed_ignores_new_turn_and_keeps_new_conn_pending() {
    use crate::codex::elicitation::CodexApprovalKind;
    let (state, mut rx) = CodexState::for_test();
    let state = Arc::new(state);
    let (old_rpc, old_inbound, _p1) = duplex_rpc(2048);
    let (new_rpc, _in2, _p2) = duplex_rpc(2048);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&old_rpc),
            thread_id: "old".into(),
            applied_override: Mutex::new((None, None)),
        }))
        .await;
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    assert!(state.flags.bind_conn(t2, 999));
    let _ = state
        .approvals
        .insert_if(
            || true,
            super::PendingApproval {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(10),
                kind: CodexApprovalKind::Standard,
                turn_gen: t2,
            },
        )
        .await;

    let pump = tokio::spawn(crate::codex::inbound::pump_inbound(
        Arc::clone(&state),
        Arc::clone(&old_rpc),
        old_inbound,
    ));
    old_rpc.shutdown().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), pump)
        .await
        .expect("pump 退出")
        .expect("无 panic");

    assert!(state.flags.running(t2));
    crate::test_support::assert_drained_count(
        &state.approvals,
        1,
        |a| Arc::ptr_eq(&a.rpc, &new_rpc),
        "新连接审批不得被误撤",
    )
    .await;
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}

#[tokio::test]
async fn r2_codex_remote_json_error_cancelled_reset_compact_keepalive_and_quota_proxy() {
    use crate::codex::quota::{CodexQuotaCache, finalize_codex_rpc_quota};
    use crate::codex::tools::map_tool_completed_with_output;
    use crate::codex::turn::{classify_codex_failure, run_compact_with_live};
    use crate::traits::ProviderError;
    use mesh_protocol::ErrorCode;

    // 1) 远端 RPC 拒绝剥离 ProviderError Display 前缀后可准确解析内嵌 JSON 错误码。
    let (state, _rx) = CodexState::for_test();
    let remote_err = ProviderError::Process(r#"{"error":{"code":"usage_limit_exceeded"}}"#.into());
    let payload =
        classify_codex_failure(&state, None, &remote_err, true, ErrorCode::TurnFailed).await;
    assert_eq!(payload.code, ErrorCode::RateLimited);
    assert!(!payload.detail.starts_with("CLI 执行失败:"));

    // 2) turn/completed 在已取消态仍命中坏线程错误时必须拆链防下轮复用受损线程。
    let (c_state, _c_rx) = CodexState::for_test();
    let (c_rpc, _c_in, _c_peer) = duplex_rpc(2048);
    let c_live = Arc::new(super::LiveCodex {
        rpc: Arc::clone(&c_rpc),
        thread_id: "t-corrupt".into(),
        applied_override: Mutex::new((None, None)),
    });
    c_state.conn.set(Arc::clone(&c_live)).await;
    *c_state.external_id.lock().await = Some("t-corrupt".into());
    let tg = c_state.flags.try_begin_turn().expect("begin");
    assert!(
        c_state
            .conn
            .bind_turn(&c_live, &c_state.flags, tg)
            .await
            .is_some()
    );
    *c_state.active_turn_id.lock().await = Some("turn-c".into());
    assert_eq!(c_state.flags.mark_cancelled(), Some(tg));
    crate::codex::routing::route_notification(
        &c_state,
        &c_rpc,
        "turn/completed".into(),
        json!({
            "threadId": "t-corrupt",
            "turn": {
                "id": "turn-c",
                "status": "failed",
                "error": { "codexErrorInfo": "invalid_encrypted_content", "message": "corrupt" }
            }
        }),
    )
    .await;
    assert!(
        c_state.conn.get().await.is_none(),
        "取消态命中坏线程也必须拆链"
    );
    assert!(c_rpc.is_closed());

    // 3) /compact 在发包前（flush_inbound 阶段）取消必须保活健康连接。
    let (k_state, mut k_rx) = CodexState::for_test();
    let k_state = Arc::new(k_state);
    let (k_rpc, _k_in, _k_peer) = duplex_rpc(2048);
    let k_live = Arc::new(super::LiveCodex {
        rpc: Arc::clone(&k_rpc),
        thread_id: "t-keep".into(),
        applied_override: Mutex::new((None, None)),
    });
    k_state.conn.set(Arc::clone(&k_live)).await;
    let k_gen = k_state.flags.try_begin_turn().expect("begin compact");
    let compact_task = tokio::spawn({
        let st = Arc::clone(&k_state);
        let live = Arc::clone(&k_live);
        async move { run_compact_with_live(&st, k_gen, live).await }
    });
    tokio::task::yield_now().await;
    assert_eq!(k_state.flags.mark_cancelled(), Some(k_gen));
    tokio::time::timeout(std::time::Duration::from_secs(1), compact_task)
        .await
        .expect("发包前取消应立即结束")
        .expect("join");
    assert!(!k_rpc.is_closed(), "/compact 发包前取消不得拆毁健康连接");
    assert!(matches!(
        k_rx.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));

    // 4) tools.rs 识别 status == "interrupted" 为 ok=false。
    let interrupted_tool = map_tool_completed_with_output(
        &json!({"item": {"type": "commandExecution", "id": "cmd-i", "status": "interrupted"}}),
        None,
    );
    assert!(matches!(
        interrupted_tool.as_slice(),
        [DriverEvent::ToolFinished { ok: false, .. }]
    ));

    // 5) API Key 账号统一返回 "API 密钥"，非官方代理 base_url 跳过额度探测时不得硬编码覆盖套餐名。
    let qcache = CodexQuotaCache::default();
    let api_key_snap = finalize_codex_rpc_quota(
        &qcache,
        Some(json!({ "account": { "type": "apiKey" } })),
        None,
        None,
    );
    assert_eq!(api_key_snap.plan_label.as_deref(), Some("API 密钥"));
    let proxy_snap = finalize_codex_rpc_quota(
        &qcache,
        Some(json!({ "account": { "type": "chatgpt", "planType": "plus" } })),
        None,
        Some(json!({ "config": { "base_url": "https://proxy.example.com/v1" } })),
    );
    assert!(proxy_snap.logged_in);
    assert_eq!(proxy_snap.plan_label.as_deref(), Some("Plus"));
    let proxy_no_plan = finalize_codex_rpc_quota(
        &qcache,
        None,
        None,
        Some(json!({ "config": { "base_url": "https://proxy.example.com/v1" } })),
    );
    assert!(proxy_no_plan.plan_label.is_none());
}

#[tokio::test]
async fn live_codex_is_writable_reflects_broken_pipe_and_closed_rpc() {
    use crate::conn_slot::LiveProcess;
    use crate::stdio::jsonrpc::JsonRpcClient;
    use crate::stdio::ndjson::NdjsonChannel;

    let ((w, r), (_pw, pr)) = (tokio::io::duplex(64), tokio::io::duplex(64));
    drop(r);
    let (ch, raw_rx) = NdjsonChannel::from_streams(w, pr);
    let (rpc, _inbound) = JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let live = Arc::new(super::LiveCodex {
        rpc: Arc::clone(&rpc),
        thread_id: "t-pipe".into(),
        applied_override: Mutex::new((None, None)),
    });
    assert!(live.is_writable());

    // 触发 BrokenPipe：stdout 仍保持排空（is_closed=false），但 is_writable() 必须立即转 false。
    assert!(live.rpc.notify("ping", json!({})).await.is_err());
    assert!(!live.is_closed());
    assert!(!live.is_writable());

    let slot: crate::session_kit::ConnSlot<super::LiveCodex> = Default::default();
    slot.set(Arc::clone(&live)).await;
    assert!(
        slot.get_alive().await.is_none(),
        "不可写 LiveCodex 不得被 ConnSlot 判定为存活"
    );

    live.rpc.shutdown().await;
    assert!(live.is_closed());
    assert!(!live.is_writable());
}
