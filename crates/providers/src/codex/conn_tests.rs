//! Codex 连接层单元测试。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use mesh_protocol::PermissionMode;
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

use super::CodexState;
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::traits::DriverEvent;

impl CodexState {
    pub(in crate::codex) fn for_test() -> (Self, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Self {
            bin: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(None),
            model: Mutex::new("default".into()),
            effort: Mutex::new(None),
            fast: Mutex::new(false),
            permission: Mutex::new(PermissionMode::Auto),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            settings_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(None),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            quota_cache: Arc::new(CodexQuotaCache::default()),
            flags: TurnFlags::default(),
            compacting: AtomicBool::new(false),
        };
        (state, rx)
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
    let (io_old, _p1) = tokio::io::duplex(1024);
    let (r1, w1) = tokio::io::split(io_old);
    let (ch1, rx1) = crate::stdio::ndjson::NdjsonChannel::from_streams(w1, r1);
    let (old_rpc, _in1) = crate::stdio::jsonrpc::JsonRpcClient::new(ch1, rx1);
    let old_rpc = Arc::new(old_rpc);

    let (io_new, _p2) = tokio::io::duplex(1024);
    let (r2, w2) = tokio::io::split(io_new);
    let (ch2, rx2) = crate::stdio::ndjson::NdjsonChannel::from_streams(w2, r2);
    let (new_rpc, _in2) = crate::stdio::jsonrpc::JsonRpcClient::new(ch2, rx2);
    let new_rpc = Arc::new(new_rpc);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&new_rpc),
            thread_id: "new-thread".into(),
        }))
        .await;
    *state.external_id.lock().await = Some("new-thread".into());

    super::handle_thread_closed(&state, &old_rpc).await;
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
    let (io, _peer) = tokio::io::duplex(2048);
    let (r, w) = tokio::io::split(io);
    let (ch, raw_rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&rpc),
            thread_id: "t-broken".into(),
        }))
        .await;
    *state.external_id.lock().await = Some("t-broken".into());
    let _gen = state.flags.try_begin_turn().expect("begin turn");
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
    use tokio::io::AsyncBufReadExt;
    let (state, _rx) = CodexState::for_test();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (r, w) = tokio::io::split(client_io);
    let (ch, raw_rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(w, r);
    let (rpc, _inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let mut server_lines = tokio::io::BufReader::new(server_io).lines();

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&rpc),
            thread_id: "t1".into(),
        }))
        .await;
    let _gen = state.flags.try_begin_turn().expect("begin");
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
    let line = tokio::time::timeout(std::time::Duration::from_secs(2), server_lines.next_line())
        .await
        .expect("收到驱逐错误回包")
        .expect("io ok")
        .expect("line");
    let reply: serde_json::Value = serde_json::from_str(&line).expect("json");
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], -32603);
}

#[tokio::test]
async fn thread_closed_and_old_rpc_exit_preserve_new_turn_and_new_conn_pending() {
    use crate::codex::elicitation::CodexApprovalKind;
    let (state, mut rx) = CodexState::for_test();
    let (io_old, _p1) = tokio::io::duplex(2048);
    let (r1, w1) = tokio::io::split(io_old);
    let (ch1, rx1) = crate::stdio::ndjson::NdjsonChannel::from_streams(w1, r1);
    let (old_rpc, _in1) = crate::stdio::jsonrpc::JsonRpcClient::new(ch1, rx1);
    let old_rpc = Arc::new(old_rpc);

    let (io_new, _p2) = tokio::io::duplex(2048);
    let (r2, w2) = tokio::io::split(io_new);
    let (ch2, rx2) = crate::stdio::ndjson::NdjsonChannel::from_streams(w2, r2);
    let (new_rpc, _in2) = crate::stdio::jsonrpc::JsonRpcClient::new(ch2, rx2);
    let new_rpc = Arc::new(new_rpc);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&old_rpc),
            thread_id: "old-thread".into(),
        }))
        .await;
    // 新轮 T2 尚未绑定到 old_rpc（模拟释锁窗口内开启的新轮）。
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    let _ = state.turn_stream.lock().await.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({ "itemId": "t2-item" }),
        "keep".into(),
    );
    let _ = state
        .approvals
        .insert_if(
            || true,
            super::PendingApproval {
                rpc: Arc::clone(&old_rpc),
                rpc_id: json!(1),
                kind: CodexApprovalKind::Standard,
            },
        )
        .await;
    let _ = state
        .approvals
        .insert_if(
            || true,
            super::PendingApproval {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(2),
                kind: CodexApprovalKind::Standard,
            },
        )
        .await;
    let _ = state
        .questions
        .insert_if(
            || true,
            super::PendingQuestion {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(3),
                question_keys: vec!["q".into()],
            },
        )
        .await;

    super::handle_thread_closed(&state, &old_rpc).await;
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
    assert_eq!(
        state
            .approvals
            .drain_if(|a| Arc::ptr_eq(&a.rpc, &new_rpc))
            .await
            .len(),
        1
    );
    assert_eq!(
        state
            .questions
            .drain_if(|q| Arc::ptr_eq(&q.rpc, &new_rpc))
            .await
            .len(),
        1
    );
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}

#[tokio::test]
async fn codex_pump_closed_ignores_new_turn_and_keeps_new_conn_pending() {
    use crate::codex::elicitation::CodexApprovalKind;
    let (state, mut rx) = CodexState::for_test();
    let state = Arc::new(state);
    let (io_old, _p1) = tokio::io::duplex(2048);
    let (r1, w1) = tokio::io::split(io_old);
    let (ch1, rx1) = crate::stdio::ndjson::NdjsonChannel::from_streams(w1, r1);
    let (old_rpc, old_inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch1, rx1);
    let old_rpc = Arc::new(old_rpc);

    let (io_new, _p2) = tokio::io::duplex(2048);
    let (r2, w2) = tokio::io::split(io_new);
    let (ch2, rx2) = crate::stdio::ndjson::NdjsonChannel::from_streams(w2, r2);
    let (new_rpc, _in2) = crate::stdio::jsonrpc::JsonRpcClient::new(ch2, rx2);
    let new_rpc = Arc::new(new_rpc);

    state
        .conn
        .set(Arc::new(super::LiveCodex {
            rpc: Arc::clone(&old_rpc),
            thread_id: "old".into(),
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
            },
        )
        .await;

    let pump = tokio::spawn(super::pump_inbound(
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
    assert_eq!(
        state
            .approvals
            .drain_if(|a| Arc::ptr_eq(&a.rpc, &new_rpc))
            .await
            .len(),
        1
    );
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}
