use std::path::PathBuf;

use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::acp::conn::{LiveConn, pump_inbound};
use crate::session_kit::unavailable_provider_info;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;

struct StubAdapter;

#[async_trait]
impl AcpAdapter for StubAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
        (
            unavailable_provider_info(ProviderKind::Agy, "Stub", "ACP"),
            Vec::new(),
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Err(ProviderError::Unavailable("test stub".into()))
    }
}

type TestSession = (
    AcpSession,
    mpsc::UnboundedReceiver<DriverEvent>,
    tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
);

async fn setup_session(permission: PermissionMode) -> TestSession {
    let (session, rpc, inbound_rx) = setup_unpumped(permission).await;
    tokio::spawn(pump_inbound(Arc::clone(&session.0.state), rpc, inbound_rx));
    session
}

async fn setup_unpumped(
    permission: PermissionMode,
) -> (TestSession, Arc<JsonRpcClient>, mpsc::Receiver<RpcInbound>) {
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, inbound_rx) = JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let (events, rx) = mpsc::unbounded_channel();
    let state = Arc::new(AcpState {
        adapter: Arc::new(StubAdapter),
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
    state
        .conn
        .set(Arc::new(LiveConn::for_test(
            Arc::clone(&rpc),
            "sid-1".into(),
        )))
        .await;
    let session = AcpSession {
        state,
        cancel_grace: Duration::from_secs(5),
    };
    (
        (session, rx, BufReader::new(sr).lines(), sw),
        rpc,
        inbound_rx,
    )
}

async fn send_json<W: AsyncWriteExt + Unpin>(w: &mut W, value: &Value) {
    let line = format!("{}\n", serde_json::to_string(value).expect("ser"));
    w.write_all(line.as_bytes()).await.expect("write");
    w.flush().await.expect("flush");
}

async fn recv_json<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .expect("read timeout")
        .expect("read err")
        .expect("eof");
    serde_json::from_str(&line).expect("parse")
}

async fn recv_event(rx: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("event timeout")
        .expect("event closed")
}

async fn send_perm_request<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    id: u64,
    option_id: &str,
    kind: &str,
) {
    send_json(
        w,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sid-1",
                "toolCall": { "kind": "execute", "title": "echo hi" },
                "options": [{ "optionId": option_id, "kind": kind }]
            }
        }),
    )
    .await;
}

async fn finish_prompt<W: AsyncWriteExt + Unpin>(w: &mut W, prompt_id: &Value) {
    send_json(
        w,
        &json!({ "jsonrpc": "2.0", "id": prompt_id, "result": { "stopReason": "end_turn" } }),
    )
    .await;
}

#[tokio::test]
async fn ask_mode_allow_always_resets_conn_on_turn_finish() {
    let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Ask).await;
    session
        .send_turn(TurnInput::text("run"))
        .await
        .expect("send_turn");
    let prompt_req = recv_json(&mut srv_in).await;
    assert_eq!(prompt_req["method"], "session/prompt");

    // 服务端仅提供 allow_always，用户在 Ask 模式下批准后，轮末必须关闭连接清除永久放行缓存。
    send_perm_request(&mut srv_out, 77, "always", "allow_always").await;
    let approval_id = match recv_event(&mut rx).await {
        DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
        other => panic!("期望审批请求，实际 {other:?}"),
    };
    session
        .respond_approval(&approval_id, ApprovalDecision::Allow)
        .await
        .expect("respond approval");
    let perm_reply = recv_json(&mut srv_in).await;
    assert_eq!(perm_reply["id"], 77);
    assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

    finish_prompt(&mut srv_out, &prompt_req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::ProcessStateChanged { alive: false }
    ));
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    assert!(
        !session.process_status().await.alive,
        "Ask 模式放行 allow_always 后，轮末必须立即关闭连接"
    );
    assert!(session.state.conn.get().await.is_none());
}

#[tokio::test]
async fn auto_allow_always_switched_to_ask_mid_turn_resets_conn_in_run_turn() {
    let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("auto run"))
        .await
        .expect("send_turn");
    let prompt_req = recv_json(&mut srv_in).await;

    send_perm_request(&mut srv_out, 88, "always", "allow_always").await;
    let perm_reply = recv_json(&mut srv_in).await;
    assert_eq!(perm_reply["id"], 88);
    assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

    // 轮次进行中从 Auto 切回 Ask：此时不断开正在跑的连接，留待 run_turn 收尾前立即释放。
    session
        .set_permission(PermissionMode::Ask)
        .await
        .expect("switch to ask");
    assert!(session.process_status().await.alive);

    finish_prompt(&mut srv_out, &prompt_req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::ProcessStateChanged { alive: false }
    ));
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    assert!(
        !session.process_status().await.alive,
        "轮中切回 Ask 后，run_turn 收尾必须真正复位连接"
    );
}

#[tokio::test]
async fn ask_mode_allow_once_keeps_conn_alive() {
    let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Ask).await;
    session
        .send_turn(TurnInput::text("once"))
        .await
        .expect("send_turn");
    let prompt_req = recv_json(&mut srv_in).await;

    send_perm_request(&mut srv_out, 99, "once", "allow_once").await;
    let approval_id = match recv_event(&mut rx).await {
        DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
        other => panic!("期望审批请求，实际 {other:?}"),
    };
    session
        .respond_approval(&approval_id, ApprovalDecision::Allow)
        .await
        .expect("respond");
    let _ = recv_json(&mut srv_in).await;
    finish_prompt(&mut srv_out, &prompt_req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    assert!(session.process_status().await.alive);
    session.stop().await.expect("stop");
}

#[tokio::test]
async fn interrupt_closes_unresponsive_prompt_and_finishes_once() {
    let (mut session, mut rx, mut lines, _out) = setup_session(PermissionMode::Auto).await;
    session.cancel_grace = Duration::from_millis(20);
    session
        .send_turn(TurnInput::text("等待"))
        .await
        .expect("发起");
    assert_eq!(recv_json(&mut lines).await["method"], "session/prompt");
    session.interrupt().await.expect("打断");
    assert_eq!(recv_json(&mut lines).await["method"], "session/cancel");
    let mut finished = 0;
    for _ in 0..2 {
        match recv_event(&mut rx).await {
            DriverEvent::TurnFinished {
                interrupted: true,
                ok: false,
                error: None,
                ..
            } => finished += 1,
            DriverEvent::ProcessStateChanged { alive: false } => {}
            other => panic!("意外事件：{other:?}"),
        }
    }
    assert_eq!(finished, 1);
    assert!(!session.state.flags.is_active());
    assert!(!session.process_status().await.alive);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn interrupt_with_native_ack_keeps_connection() {
    let (session, mut rx, mut lines, mut out) = setup_session(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("等待"))
        .await
        .expect("发起");
    let req = recv_json(&mut lines).await;
    session.interrupt().await.expect("打断");
    assert_eq!(recv_json(&mut lines).await["method"], "session/cancel");
    finish_prompt(&mut out, &req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished {
            interrupted: true,
            ..
        }
    ));
    assert!(session.process_status().await.alive);
}

async fn recv_inbound(inbound: &mut mpsc::Receiver<RpcInbound>) -> RpcInbound {
    tokio::time::timeout(Duration::from_secs(1), inbound.recv())
        .await
        .expect("等待入站超时")
        .expect("入站关闭")
}

#[tokio::test]
async fn error_response_waits_for_queued_text_and_tool_completion() {
    let ((session, mut rx, mut lines, mut out), rpc, mut inbound) =
        setup_unpumped(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("测试"))
        .await
        .expect("发起");
    let RpcInbound::Barrier(ack) = recv_inbound(&mut inbound).await else {
        panic!("缺少轮前栅栏")
    };
    ack.send(()).expect("轮前确认");
    let prompt = recv_json(&mut lines).await;
    for update in [
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"尾文"}}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"x","status":"completed"}),
    ] {
        send_json(&mut out, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":update}})).await;
    }
    send_json(
        &mut out,
        &json!({"jsonrpc":"2.0","id":prompt["id"],"error":{"code":-32000,"message":"上游异常"}}),
    )
    .await;
    // 在确认错误路径已送入栅栏前故意不启动消费者，消除任务调度顺序的影响。
    let (tx, queued) = mpsc::channel(3);
    for _ in 0..3 {
        tx.try_send(recv_inbound(&mut inbound).await).expect("入队");
    }
    drop(tx);
    pump_inbound(Arc::clone(&session.state), rpc, queued).await;
    assert!(matches!(recv_event(&mut rx).await, DriverEvent::TextDelta { text } if text == "尾文"));
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::ToolStarted { .. }
    ));
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::ToolFinished { .. }
    ));
    assert!(
        matches!(recv_event(&mut rx).await, DriverEvent::TurnFinished { ok:false, error: Some(e), .. } if e.detail.contains("上游异常"))
    );
}

#[tokio::test]
async fn failed_barrier_does_not_mask_original_prompt_error() {
    let ((session, mut rx, mut lines, mut out), _rpc, mut inbound) =
        setup_unpumped(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("测试"))
        .await
        .expect("发起");
    let RpcInbound::Barrier(ack) = recv_inbound(&mut inbound).await else {
        panic!("缺少轮前栅栏")
    };
    ack.send(()).expect("轮前确认");
    let prompt = recv_json(&mut lines).await;
    send_json(
        &mut out,
        &json!({"jsonrpc":"2.0","id":prompt["id"],"error":{"code":-32000,"message":"原始错误"}}),
    )
    .await;
    let RpcInbound::Barrier(ack) = recv_inbound(&mut inbound).await else {
        panic!("缺少错误收尾栅栏")
    };
    drop(ack);
    assert!(
        matches!(recv_event(&mut rx).await, DriverEvent::TurnFinished {ok:false, error:Some(e),..} if e.detail.contains("原始错误"))
    );
}

#[tokio::test]
async fn set_model_failure_keeps_previous_desired_model_and_next_turn_succeeds() {
    let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Auto).await;

    // 先成功切到合法模型，建立基线。
    let first = session.set_model("good-model", Some("medium"), false, true, None);
    let first_srv = async {
        let req = recv_json(&mut srv_in).await;
        assert_eq!(req["method"], "session/set_model");
        assert_eq!(req["params"]["modelId"], "good-model");
        send_json(
            &mut srv_out,
            &json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }),
        )
        .await;
    };
    let (res, ()) = tokio::join!(first, first_srv);
    res.expect("首次切模型应成功");

    // 切到远端拒绝的模型：返回错误且本地 desired_model 仍维持旧值。
    let bad = session.set_model("bad-model", Some("high"), true, false, Some("1m"));
    let bad_srv = async {
        let req = recv_json(&mut srv_in).await;
        assert_eq!(req["method"], "session/set_model");
        assert_eq!(req["params"]["modelId"], "bad-model");
        send_json(
            &mut srv_out,
            &json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "error": { "code": -32000, "message": "unsupported model" }
            }),
        )
        .await;
    };
    let (bad_res, ()) = tokio::join!(bad, bad_srv);
    assert!(bad_res.is_err());
    assert_eq!(
        *session.state.desired_model.lock().await,
        DesiredModel {
            model: "good-model".into(),
            effort: Some("medium".into()),
        }
    );

    // 后续轮次必须以旧合法模型重新同步并正常完成，不被失败切换毒化。
    session
        .send_turn(TurnInput::text("继续"))
        .await
        .expect("send_turn");
    let resync = recv_json(&mut srv_in).await;
    assert_eq!(resync["method"], "session/set_model");
    assert_eq!(resync["params"]["modelId"], "good-model");
    send_json(
        &mut srv_out,
        &json!({ "jsonrpc": "2.0", "id": resync["id"], "result": {} }),
    )
    .await;
    let prompt = recv_json(&mut srv_in).await;
    assert_eq!(prompt["method"], "session/prompt");
    finish_prompt(&mut srv_out, &prompt["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
}

#[tokio::test]
async fn turn_started_during_model_change_waits_for_confirmed_model() {
    let (session, mut events, mut lines, mut out) = setup_session(PermissionMode::Auto).await;
    let switching = session.set_model("next", None, false, false, None);
    let server = async {
        let request = recv_json(&mut lines).await;
        assert_eq!(request["method"], "session/set_model");
        // RPC 期间 `desired_model` 锁必须已释放，由 `ready_gate` 串行化等待确认。
        assert!(session.state.desired_model.try_lock().is_ok());
        assert!(session.state.ready_gate.try_lock().is_err());
        session.send_turn(TurnInput::text("继续")).await.unwrap();
        send_json(&mut out, &json!({"id":request["id"],"result":{}})).await;
        let prompt = recv_json(&mut lines).await;
        assert_eq!(prompt["method"], "session/prompt");
        finish_prompt(&mut out, &prompt["id"]).await;
    };
    let (result, ()) = tokio::join!(switching, server);
    result.unwrap();
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    assert_eq!(session.state.desired_model.lock().await.model, "next");
}

#[tokio::test]
async fn steer_closes_conn_when_main_turn_dropped_waiter_and_blocks_after_cancel() {
    let (session, _rx, _srv_in, _srv_out) = setup_session(PermissionMode::Auto).await;
    // 用极小双工缓冲让 `start_call` 写帧时挂起，从而确定性地在写完前丢弃 `done_rx` 触发 `done_tx.send` 失败。
    let (client_io, server_io) = tokio::io::duplex(16);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, _sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(cw, cr);
    let (rpc, _inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "s-steer".into());
    live.native_steer = true;
    session.state.conn.set(Arc::new(live)).await;
    let turn_gen = session.state.flags.try_begin_turn().expect("begin");

    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    *session.state.active_steer.lock().await = Some(SteerHandle {
        turn_gen,
        rpc: Arc::clone(&rpc),
        session_id: "s-steer".into(),
        tx: steer_tx,
    });
    let mut lines = tokio::io::BufReader::new(sr).lines();
    let steer_input = TurnInput::text("这是一段超过十六字节缓冲的插话正文");
    let steer_fut = session.steer(&steer_input);
    let drain_after_drop = async {
        // 先取走并丢弃 `done_rx`（模拟主轮收尾退出），再排空管道让 `start_call` 写帧返回 `Ok(waiter)`。
        let done_rx = steer_rx.recv().await.expect("已入队");
        drop(done_rx);
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .expect("收到写入帧")
            .expect("io ok")
            .expect("line");
        assert!(line.contains("session/prompt"));
    };
    let (res, ()) = tokio::join!(steer_fut, drain_after_drop);
    assert!(
        matches!(res, Err(ProviderError::Process(_))),
        "主轮退出丢弃 waiter 时必须返回 Process 错误: {res:?}"
    );
    assert!(rpc.is_closed(), "主轮退出丢失 waiter 必须关停连接防串轮");

    // 场景 2：轮次取消后发起 steer 必须拒绝且绝不写入新的 session/prompt。
    session.state.flags.mark_cancelled();
    let err = session
        .steer(&TurnInput::text("已取消"))
        .await
        .expect_err("已取消轮次不可插话");
    assert!(matches!(err, ProviderError::Unsupported(_)));
}

#[tokio::test]
async fn set_model_back_to_default_restores_remote_default_and_clears_applied() {
    let (session, _rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Auto).await;
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_io);
    let (sr, mut sw) = tokio::io::split(server_io);
    let (ch, raw_rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(cw, cr);
    let (rpc, _inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    let live = Arc::new(
        LiveConn::for_test(Arc::clone(&rpc), "s-def".into()).with_default_model("base-default"),
    );
    session.state.conn.set(Arc::clone(&live)).await;
    let mut lines = tokio::io::BufReader::new(sr).lines();

    // 先切至显式模型，再切回 "default"，必须向远端重设回 "base-default"。
    let (r1, ()) = tokio::join!(
        session.set_model("custom-pro", None, false, false, None),
        async {
            let req = recv_json(&mut lines).await;
            assert_eq!(req["params"]["modelId"], "custom-pro");
            send_json(&mut sw, &json!({"id": req["id"], "result": {}})).await;
        }
    );
    r1.expect("切显式模型");

    let (r2, ()) = tokio::join!(
        session.set_model("default", None, false, false, None),
        async {
            let req = recv_json(&mut lines).await;
            assert_eq!(req["method"], "session/set_model");
            assert_eq!(req["params"]["modelId"], "base-default");
            send_json(&mut sw, &json!({"id": req["id"], "result": {}})).await;
        }
    );
    r2.expect("切回默认模型");
    let _ = (&mut srv_in, &mut srv_out);
}

#[tokio::test]
async fn next_steered_waiter_cancels_and_shuts_down_on_grace_timeout() {
    let (session, _rx, _srv_in, _srv_out) = setup_session(PermissionMode::Auto).await;
    let (client_io, _server_io) = tokio::io::duplex(1024);
    let (cr, cw) = tokio::io::split(client_io);
    let (ch, raw_rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(cw, cr);
    let (rpc, _inbound) = crate::stdio::jsonrpc::JsonRpcClient::new(ch, raw_rx);
    let turn_gen = session.state.flags.try_begin_turn().expect("begin turn");
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    let (_tx_pending, rx_pending) = oneshot::channel();
    steer_tx.send(rx_pending).expect("send pending");
    assert_eq!(session.state.flags.mark_cancelled(), Some(turn_gen));
    let mut usage = None;
    let next = next_steered_waiter(
        &session.state,
        &rpc,
        turn_gen,
        Duration::from_millis(20),
        &mut steer_rx,
        &mut usage,
    )
    .await;
    assert!(matches!(next, SteerNext::Cancelled));
    assert!(rpc.is_closed(), "cancel_grace 超时后必须关停连接");
}
