//! ACP 入站关闭隔离与探测代号防回写单元测试。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, PermissionMode, ProviderInfo, ProviderKind};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc};

use super::{AcpAdapter, AcpDriver, AcpModel};
use crate::acp::conn::{AcpState, DesiredModel, LiveConn, PendingApproval, SteerHandle};
use crate::acp::elicitation::{ElicitationEnvelope, parse_elicitation_request};
use crate::acp::inbound::{handle_permission, pump_inbound};
use crate::acp::question_flow::{PendingQuestion, handle_elicitation, handle_interaction_question};
use crate::acp::session::AcpSession;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverSession, ProviderError, TurnInput};

struct DummyAdapter {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl AcpAdapter for DummyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
        self.started.notify_one();
        self.release.notified().await;
        (
            crate::session_kit::unavailable_provider_info(ProviderKind::Agy, "Agy", "ACP"),
            vec![AcpModel {
                id: "stale-model".into(),
                name: "Stale".into(),
            }],
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Ok((PathBuf::from("agy"), vec![]))
    }
}

fn mock_rpc() -> (Arc<JsonRpcClient>, mpsc::Receiver<RpcInbound>) {
    let (io, _peer) = tokio::io::duplex(2048);
    let (r, w) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(w, r);
    let (rpc, inbound) = JsonRpcClient::new(ch, rx);
    (Arc::new(rpc), inbound)
}

#[tokio::test]
async fn pump_closed_cancels_only_closing_conn_pending_approvals_and_questions() {
    let adapter = Arc::new(DummyAdapter {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let (events, _rx) = mpsc::unbounded_channel();
    let state = Arc::new(AcpState {
        adapter,
        cached_models: Arc::new(Mutex::new(Vec::new())),
        cwd: std::env::temp_dir(),
        mcp_servers: Vec::<ExternalMcpServer>::new(),
        system_prompt: None,
        events,
        external_id: Mutex::new(None),
        desired_model: Mutex::new(DesiredModel {
            model: "default".into(),
            effort: None,
        }),
        known_models: Mutex::new(Vec::new()),
        permission: Mutex::new(PermissionMode::Ask),
        conn: ConnSlot::default(),
        ready_gate: Mutex::new(()),
        approvals: PendingMap::default(),
        questions: PendingMap::default(),
        flags: TurnFlags::default(),
        active_prompt: Mutex::new(None),
        active_steer: Mutex::new(None),
    });

    let (old_rpc, old_inbound) = mock_rpc();
    let (new_rpc, _new_inbound) = mock_rpc();
    state
        .conn
        .set(Arc::new(LiveConn::for_test(
            Arc::clone(&old_rpc),
            "s-old".into(),
        )))
        .await;

    let _ = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                rpc: Arc::clone(&old_rpc),
                rpc_id: json!(1),
                allow_option_id: None,
                allow_is_always: false,
                deny_option_id: None,
            },
        )
        .await;
    let _ = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(2),
                allow_option_id: None,
                allow_is_always: false,
                deny_option_id: None,
            },
        )
        .await;
    let _ = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Interaction {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(3),
                options: vec![("a".into(), "A".into())],
            },
        )
        .await;
    let parsed = parse_elicitation_request(
        &json!({
            "message": "请选择",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "choice": { "type": "string", "title": "选项" }
                }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .expect("合法 elicitation 请求");
    let _ = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Elicitation {
                rpc: Arc::clone(&old_rpc),
                rpc_id: json!(4),
                parsed,
            },
        )
        .await;
    let _: Value = json!({});

    let pump = tokio::spawn(pump_inbound(
        Arc::clone(&state),
        Arc::clone(&old_rpc),
        old_inbound,
    ));
    old_rpc.shutdown().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), pump)
        .await
        .expect("pump 退出")
        .expect("无 panic");

    assert_eq!(
        state
            .approvals
            .drain_if(|a| Arc::ptr_eq(&a.rpc, &new_rpc))
            .await
            .len(),
        1,
        "新连接审批不得被旧连接关闭误撤"
    );
    assert!(state.approvals.is_empty().await);
    assert_eq!(
        state
            .questions
            .drain_if(|q| match q {
                PendingQuestion::Elicitation { rpc, .. }
                | PendingQuestion::Interaction { rpc, .. } => Arc::ptr_eq(rpc, &new_rpc),
            })
            .await
            .len(),
        1,
        "新连接提问不得被旧连接关闭误撤"
    );
    assert!(state.questions.is_empty().await);
}

#[tokio::test]
async fn invalidate_probe_caches_drops_stale_raw_models_writeback() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = DummyAdapter {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let driver = Arc::new(AcpDriver::from_adapter(adapter));
    let raw_ref = Arc::clone(&driver.raw_models);
    *raw_ref.lock().await = vec![AcpModel {
        id: "fresh-model".into(),
        name: "Fresh".into(),
    }];

    let probe_task = tokio::spawn({
        let driver = Arc::clone(&driver);
        async move { driver.probe().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("probe 已进入");
    // 探测尚未完成前失效缓存，放行旧结果回来后绝不能覆盖 fresh-model。
    driver.invalidate_probe_caches().await;
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), probe_task)
        .await
        .expect("probe 结束")
        .expect("无 panic");
    assert_eq!(raw_ref.lock().await[0].id, "fresh-model");
}

fn build_test_state() -> (
    Arc<AcpState>,
    mpsc::UnboundedReceiver<crate::traits::DriverEvent>,
) {
    let adapter = Arc::new(DummyAdapter {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let (events, rx) = mpsc::unbounded_channel();
    let state = Arc::new(AcpState {
        adapter,
        cached_models: Arc::new(Mutex::new(Vec::new())),
        cwd: std::env::temp_dir(),
        mcp_servers: Vec::<ExternalMcpServer>::new(),
        system_prompt: None,
        events,
        external_id: Mutex::new(None),
        desired_model: Mutex::new(DesiredModel {
            model: "default".into(),
            effort: None,
        }),
        known_models: Mutex::new(Vec::new()),
        permission: Mutex::new(PermissionMode::Ask),
        conn: ConnSlot::default(),
        ready_gate: Mutex::new(()),
        approvals: PendingMap::default(),
        questions: PendingMap::default(),
        flags: TurnFlags::default(),
        active_prompt: Mutex::new(None),
        active_steer: Mutex::new(None),
    });
    (state, rx)
}

#[tokio::test]
async fn steer_blocked_write_does_not_stall_interrupt_or_stop() {
    use tokio::io::AsyncBufReadExt;
    // 场景 1：steer 写帧阻塞在极小管道时，active_steer 锁已释放，interrupt 立刻完成且写完后补发 session/cancel。
    let (state, _rx) = build_test_state();
    let (client_io, server_io) = tokio::io::duplex(16);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, _sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, _inbound) = JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "s-int".into());
    live.native_steer = true;
    state.conn.set(Arc::new(live)).await;
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    *state.active_steer.lock().await = Some(SteerHandle {
        turn_gen,
        rpc: Arc::clone(&rpc),
        session_id: "s-int".into(),
        tx: steer_tx,
    });
    let session = Arc::new(AcpSession::from_state_for_test(Arc::clone(&state)));
    let steer_task = tokio::spawn({
        let s = Arc::clone(&session);
        async move {
            s.steer(&TurnInput::text("超过十六字节缓冲的插话内容"))
                .await
        }
    });
    let done_rx = tokio::time::timeout(std::time::Duration::from_secs(2), steer_rx.recv())
        .await
        .expect("等待入队")
        .expect("done_rx");
    // active_steer 锁必须已释放，interrupt 不得被阻塞。
    assert!(state.active_steer.try_lock().is_ok());
    let mut lines = tokio::io::BufReader::new(sr).lines();
    // 先启动后台读端排空管道，随后并发打断，验证无论先后顺序最终必有落于 prompt 之后的 session/cancel。
    let reader_task = tokio::spawn(async move {
        let mut methods = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let Some(m) = v.get("method").and_then(Value::as_str)
            {
                methods.push(m.to_string());
            }
        }
        methods
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), session.interrupt())
        .await
        .expect("interrupt 不得卡在阻塞写")
        .expect("interrupt ok");
    tokio::time::timeout(std::time::Duration::from_secs(2), steer_task)
        .await
        .expect("steer 完成后返回")
        .expect("join")
        .expect("steer ok");
    let _ = done_rx.await;
    rpc.shutdown().await;
    let seen_methods = tokio::time::timeout(std::time::Duration::from_secs(2), reader_task)
        .await
        .expect("读端结束")
        .expect("join");
    let prompt_idx = seen_methods
        .iter()
        .position(|m| m == "session/prompt")
        .expect("应已发出 session/prompt");
    assert!(
        seen_methods[prompt_idx + 1..]
            .iter()
            .any(|m| m == "session/cancel"),
        "session/prompt 之后必须有补发或落地的 session/cancel: {seen_methods:?}"
    );

    // 场景 2：steer 写帧永久阻塞（服务端完全不读管道）时，stop() 必须立刻唤醒 shutdown_tx 退出且不卡死。
    let (state2, _rx2) = build_test_state();
    let (client_io2, _server_io2) = tokio::io::duplex(16);
    let (cr2, cw2) = tokio::io::split(client_io2);
    let (ch2, raw_rx2) = NdjsonChannel::from_streams(cw2, cr2);
    let (rpc2, _inbound2) = JsonRpcClient::new(ch2, raw_rx2);
    let rpc2 = Arc::new(rpc2);
    let mut live2 = LiveConn::for_test(Arc::clone(&rpc2), "s-stop".into());
    live2.native_steer = true;
    state2.conn.set(Arc::new(live2)).await;
    let turn_gen2 = state2.flags.try_begin_turn().expect("begin2");
    let (steer_tx2, mut steer_rx2) = mpsc::unbounded_channel();
    *state2.active_steer.lock().await = Some(SteerHandle {
        turn_gen: turn_gen2,
        rpc: Arc::clone(&rpc2),
        session_id: "s-stop".into(),
        tx: steer_tx2,
    });
    let session2 = Arc::new(AcpSession::from_state_for_test(Arc::clone(&state2)));
    let steer_task2 = tokio::spawn({
        let s = Arc::clone(&session2);
        async move {
            s.steer(&TurnInput::text("完全阻塞无人读取的插话内容"))
                .await
        }
    });
    let _done_rx2 = tokio::time::timeout(std::time::Duration::from_secs(2), steer_rx2.recv())
        .await
        .expect("等待入队")
        .expect("done_rx2");
    tokio::time::timeout(std::time::Duration::from_secs(1), session2.stop())
        .await
        .expect("stop 不得卡在阻塞写")
        .expect("stop ok");
    assert!(rpc2.is_closed());
    let steer_res = tokio::time::timeout(std::time::Duration::from_secs(1), steer_task2)
        .await
        .expect("阻塞 steer 必须随 stop 立即返回")
        .expect("join");
    assert!(steer_res.is_err());
}

#[tokio::test]
async fn inbound_requests_reject_orphan_insert_after_non_cancelled_turn_finish() {
    let (state, mut events) = build_test_state();
    let (rpc, _inbound) = mock_rpc();
    // 模拟轮次非取消报错收尾：`active = false, cancelled = false`。
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert_eq!(state.flags.finish_turn(turn_gen), Some(false));
    assert!(!state.flags.is_cancelled());
    assert!(!state.flags.is_active_uncancelled());

    handle_permission(
        &state,
        &rpc,
        json!(1),
        &json!({ "toolCall": { "toolCallId": "tc-1", "title": "bash" }, "options": [] }),
    )
    .await;
    handle_elicitation(
        &state,
        &rpc,
        json!(2),
        &json!({
            "message": "请选择",
            "requestedSchema": {
                "type": "object",
                "properties": { "choice": { "type": "string", "title": "选项" } }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .await;
    handle_interaction_question(
        &state,
        &rpc,
        json!(3),
        &json!({
            "toolCall": { "toolCallId": "interaction_1", "title": "选择" },
            "options": [{ "optionId": "a", "name": "选项 A" }]
        }),
    )
    .await;

    assert!(state.approvals.is_empty().await);
    assert!(state.questions.is_empty().await);
    assert!(events.try_recv().is_err(), "已收尾轮次绝不能发出孤儿事件");
}
