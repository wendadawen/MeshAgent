use super::*;
use crate::acp::conn::{LiveConn, SteerHandle, StubAdapter, pump_inbound};
use crate::acp::turn_drain::cancel_and_drain;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::BoundedRx;
use crate::test_support::{TestPeer, duplex_rpc, recv_event};
use mesh_protocol::ErrorCode;
use serde_json::Value;

type TestSession = (AcpSession, mpsc::UnboundedReceiver<DriverEvent>, TestPeer);

async fn setup_session(permission: PermissionMode) -> TestSession {
    let (session, rpc, inbound_rx) = setup_unpumped(permission).await;
    tokio::spawn(pump_inbound(Arc::clone(&session.0.state), rpc, inbound_rx));
    session
}

async fn setup_unpumped(
    permission: PermissionMode,
) -> (TestSession, Arc<JsonRpcClient>, BoundedRx<RpcInbound>) {
    let (rpc, inbound_rx, peer) = duplex_rpc(8192);
    let (state, rx) = AcpState::for_test(Arc::new(StubAdapter), permission, Some("sid-1"));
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
    ((session, rx, peer), rpc, inbound_rx)
}

async fn send_perm_request(peer: &mut TestPeer, id: u64, option_id: &str, kind: &str) {
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "sid-1",
            "toolCall": { "kind": "execute", "title": "echo hi" },
            "options": [{ "optionId": option_id, "kind": kind }]
        }
    }))
    .await;
}

async fn finish_prompt(peer: &mut TestPeer, prompt_id: &Value) {
    peer.send(
        &json!({ "jsonrpc": "2.0", "id": prompt_id, "result": { "stopReason": "end_turn" } }),
    )
    .await;
}

#[tokio::test]
async fn ask_mode_allow_always_resets_conn_on_turn_finish() {
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Ask).await;
    session
        .send_turn(TurnInput::text("run"))
        .await
        .expect("send_turn");
    let prompt_req = peer.recv().await;
    assert_eq!(prompt_req["method"], "session/prompt");

    // 服务端仅提供 allow_always，用户在 Ask 模式下批准后，轮末必须关闭连接清除永久放行缓存。
    send_perm_request(&mut peer, 77, "always", "allow_always").await;
    let approval_id = match recv_event(&mut rx).await {
        DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
        other => panic!("期望审批请求，实际 {other:?}"),
    };
    session
        .respond_approval(&approval_id, ApprovalDecision::Allow)
        .await
        .expect("respond approval");
    let perm_reply = peer.recv().await;
    assert_eq!(perm_reply["id"], 77);
    assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

    finish_prompt(&mut peer, &prompt_req["id"]).await;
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
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("auto run"))
        .await
        .expect("send_turn");
    let prompt_req = peer.recv().await;

    send_perm_request(&mut peer, 88, "always", "allow_always").await;
    let perm_reply = peer.recv().await;
    assert_eq!(perm_reply["id"], 88);
    assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

    // 轮次进行中从 Auto 切回 Ask：此时不断开正在跑的连接，留待 run_turn 收尾前立即释放。
    session
        .set_permission(PermissionMode::Ask)
        .await
        .expect("switch to ask");
    assert!(session.process_status().await.alive);

    finish_prompt(&mut peer, &prompt_req["id"]).await;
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
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Ask).await;
    session
        .send_turn(TurnInput::text("once"))
        .await
        .expect("send_turn");
    let prompt_req = peer.recv().await;

    send_perm_request(&mut peer, 99, "once", "allow_once").await;
    let approval_id = match recv_event(&mut rx).await {
        DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
        other => panic!("期望审批请求，实际 {other:?}"),
    };
    session
        .respond_approval(&approval_id, ApprovalDecision::Allow)
        .await
        .expect("respond");
    let _ = peer.recv().await;
    finish_prompt(&mut peer, &prompt_req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    assert!(session.process_status().await.alive);
    session.stop().await.expect("stop");
}

#[tokio::test]
async fn interrupt_closes_unresponsive_prompt_and_finishes_once() {
    let (mut session, mut rx, mut peer) = setup_session(PermissionMode::Auto).await;
    session.cancel_grace = Duration::from_millis(20);
    session
        .send_turn(TurnInput::text("等待"))
        .await
        .expect("发起");
    assert_eq!(peer.recv().await["method"], "session/prompt");
    session.interrupt().await.expect("打断");
    assert_eq!(peer.recv().await["method"], "session/cancel");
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
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("等待"))
        .await
        .expect("发起");
    let req = peer.recv().await;
    session.interrupt().await.expect("打断");
    assert_eq!(peer.recv().await["method"], "session/cancel");
    finish_prompt(&mut peer, &req["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished {
            interrupted: true,
            ..
        }
    ));
    assert!(session.process_status().await.alive);
}

async fn recv_inbound(inbound: &mut BoundedRx<RpcInbound>) -> RpcInbound {
    tokio::time::timeout(Duration::from_secs(1), inbound.recv())
        .await
        .expect("等待入站超时")
        .expect("入站关闭")
}

#[tokio::test]
async fn error_response_waits_for_queued_text_and_tool_completion() {
    let ((session, mut rx, mut peer), rpc, mut inbound) =
        setup_unpumped(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("测试"))
        .await
        .expect("发起");
    let RpcInbound::Barrier(ack) = recv_inbound(&mut inbound).await else {
        panic!("缺少轮前栅栏")
    };
    ack.send(()).expect("轮前确认");
    let prompt = peer.recv().await;
    for update in [
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"尾文"}}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"x","status":"completed"}),
    ] {
        peer.send(&json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid-1","update":update}})).await;
    }
    peer.send(
        &json!({"jsonrpc":"2.0","id":prompt["id"],"error":{"code":-32000,"message":"上游异常"}}),
    )
    .await;
    // 在确认错误路径已送入栅栏前故意不启动消费者，消除任务调度顺序的影响。
    let (tx, queued) = crate::stdio::ndjson::test_bounded_channel(3);
    for _ in 0..3 {
        tx.try_send((recv_inbound(&mut inbound).await, 0, None))
            .expect("入队");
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
    let ((session, mut rx, mut peer), _rpc, mut inbound) =
        setup_unpumped(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("测试"))
        .await
        .expect("发起");
    let RpcInbound::Barrier(ack) = recv_inbound(&mut inbound).await else {
        panic!("缺少轮前栅栏")
    };
    ack.send(()).expect("轮前确认");
    let prompt = peer.recv().await;
    peer.send(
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
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Auto).await;

    // 先成功切到合法模型，建立基线。
    let first = session.set_model("good-model", Some("medium"), false, false, None);
    let first_srv = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/set_model");
        assert_eq!(req["params"]["modelId"], "good-model-medium");
        peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
            .await;
    };
    let (res, ()) = tokio::join!(first, first_srv);
    res.expect("首次切模型应成功");

    // 切到远端拒绝的模型：返回错误且本地 desired_model 仍维持旧值。
    let bad = session.set_model("bad-model", Some("high"), false, false, None);
    let bad_srv = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/set_model");
        assert_eq!(req["params"]["modelId"], "bad-model-high");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "error": { "code": -32000, "message": "unsupported model" }
        }))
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
    let resync = peer.recv().await;
    assert_eq!(resync["method"], "session/set_model");
    assert_eq!(resync["params"]["modelId"], "good-model-medium");
    peer.send(&json!({ "jsonrpc": "2.0", "id": resync["id"], "result": {} }))
        .await;
    let prompt = peer.recv().await;
    assert_eq!(prompt["method"], "session/prompt");
    finish_prompt(&mut peer, &prompt["id"]).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
}

#[tokio::test]
async fn turn_started_during_model_change_waits_for_confirmed_model() {
    let (session, mut events, mut peer) = setup_session(PermissionMode::Auto).await;
    let switching = session.set_model("next", None, false, false, None);
    let server = async {
        let request = peer.recv().await;
        assert_eq!(request["method"], "session/set_model");
        // RPC 期间 `desired_model` 锁必须已释放，由 `ready_gate` 串行化等待确认。
        assert!(session.state.desired_model.try_lock().is_ok());
        assert!(session.state.ready_gate.try_lock().is_err());
        session.send_turn(TurnInput::text("继续")).await.unwrap();
        peer.send(&json!({"id":request["id"],"result":{}})).await;
        let prompt = peer.recv().await;
        assert_eq!(prompt["method"], "session/prompt");
        finish_prompt(&mut peer, &prompt["id"]).await;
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
    let (session, _rx, _srv) = setup_session(PermissionMode::Auto).await;
    // 用极小双工缓冲让 `start_call` 写帧时挂起，从而确定性地在写完前丢弃 `done_rx` 触发 `done_tx.send` 失败。
    let (rpc, _inbound, mut peer) = duplex_rpc(16);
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
    let steer_input = TurnInput::text("这是一段超过十六字节缓冲的插话正文");
    let steer_fut = session.steer(&steer_input);
    let drain_after_drop = async {
        // 先取走并丢弃 `done_rx`（模拟主轮收尾退出），再排空管道让 `start_call` 写帧返回 `Ok(waiter)`。
        let done_rx = steer_rx.recv().await.expect("已入队");
        drop(done_rx);
        let line = peer.recv_line().await.expect("收到写入帧");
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
    let (session, _rx, _srv) = setup_session(PermissionMode::Auto).await;
    let (rpc, _inbound, mut peer) = duplex_rpc(8192);
    let live = Arc::new(
        LiveConn::for_test(Arc::clone(&rpc), "s-def".into()).with_default_model("base-default"),
    );
    session.state.conn.set(Arc::clone(&live)).await;

    // 先切至显式模型，再切回 "default"，必须向远端重设回 "base-default"。
    let (r1, ()) = tokio::join!(
        session.set_model("custom-pro", None, false, false, None),
        async {
            let req = peer.recv().await;
            assert_eq!(req["params"]["modelId"], "custom-pro");
            peer.send(&json!({"id": req["id"], "result": {}})).await;
        }
    );
    r1.expect("切显式模型");

    let (r2, ()) = tokio::join!(
        session.set_model("default", None, false, false, None),
        async {
            let req = peer.recv().await;
            assert_eq!(req["method"], "session/set_model");
            assert_eq!(req["params"]["modelId"], "base-default");
            peer.send(&json!({"id": req["id"], "result": {}})).await;
        }
    );
    r2.expect("切回默认模型");
}

#[tokio::test]
async fn cancel_and_drain_shuts_down_conn_on_pending_steer_grace_timeout() {
    let (session, _rx, _srv) = setup_session(PermissionMode::Auto).await;
    let (rpc, _inbound, _peer) = duplex_rpc(1024);
    let turn_gen = session.state.flags.try_begin_turn().expect("begin turn");
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    let (_tx_pending, rx_pending) = oneshot::channel();
    steer_tx.send(rx_pending).expect("send pending");
    assert_eq!(session.state.flags.mark_cancelled(), Some(turn_gen));
    let mut incoming = tokio::task::JoinSet::new();
    let mut inflight = tokio::task::JoinSet::new();
    let mut usage = None;
    cancel_and_drain(
        &session.state,
        &rpc,
        Duration::from_millis(20),
        &mut incoming,
        &mut inflight,
        &mut steer_rx,
        &mut usage,
    )
    .await;
    assert!(rpc.is_closed(), "cancel_grace 超时后必须关停连接");
}

#[tokio::test]
async fn set_model_during_active_turn_does_not_wait_for_ready_gate() {
    let (session, _rx, _peer) = setup_session(PermissionMode::Auto).await;
    let _turn_gen = session.state.flags.try_begin_turn().expect("begin turn");
    // 模拟冷启动握手正持有 ready_gate：活跃轮中切模型必须立即更新目标并返回，不得阻塞。
    let _ready_hold = session.state.ready_gate.lock().await;
    tokio::time::timeout(
        Duration::from_millis(200),
        session.set_model("fast-next", Some("low"), false, false, None),
    )
    .await
    .expect("活跃轮切模型不得阻塞于 ready_gate")
    .expect("set_model 成功");
    assert_eq!(
        *session.state.desired_model.lock().await,
        DesiredModel {
            model: "fast-next".into(),
            effort: Some("low".into()),
        }
    );
}

#[tokio::test]
async fn abnormal_stop_reason_fails_turn_with_readable_error() {
    let (session, mut rx, mut peer) = setup_session(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("test refusal"))
        .await
        .expect("send_turn");
    let prompt_req = peer.recv().await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": prompt_req["id"],
        "result": { "stopReason": "max_tokens" }
    }))
    .await;
    match recv_event(&mut rx).await {
        DriverEvent::TurnFinished {
            ok,
            interrupted,
            error,
            ..
        } => {
            assert!(!ok && !interrupted);
            let err = error.expect("非 end_turn 必须回报错误");
            assert_eq!(err.code, ErrorCode::TurnFailed);
            assert!(err.detail.contains("max_tokens"));
        }
        other => panic!("期望失败 TurnFinished，实际 {other:?}"),
    }
}

#[tokio::test]
async fn immediate_eof_after_prompt_reply_still_flushes_trailing_text_delta() {
    let ((session, mut rx, mut peer), rpc, mut inbound_rx) =
        setup_unpumped(PermissionMode::Auto).await;
    session
        .send_turn(TurnInput::text("tail"))
        .await
        .expect("send_turn");
    // 先放行 execute_turn 开局复用连接前的 flush_inbound 栅栏，随后暂停消费以复现 EOF 竞态。
    let Some(RpcInbound::Barrier(ack)) = inbound_rx.recv().await else {
        panic!("期望开局 flush_inbound 栅栏");
    };
    let _ = ack.send(());
    let prompt_req = peer.recv().await;
    // 远端顺序写出最后一段正文、prompt 回包，然后立刻 EOF 关闭管道（此时尚未启动 pump_inbound）。
    peer.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sid-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "最后一段关键回复" }
            }
        }
    }))
    .await;
    finish_prompt(&mut peer, &prompt_req["id"]).await;
    drop(peer);
    // 确定性等待底层分派循环已观察到 EOF 并完成入队收尾，再启动 pump_inbound。
    tokio::time::timeout(Duration::from_secs(2), rpc.wait_closed())
        .await
        .expect("等待管道关闭超时");
    tokio::spawn(pump_inbound(Arc::clone(&session.state), rpc, inbound_rx));

    let mut text = String::new();
    let mut finished_ok = false;
    for _ in 0..10 {
        match recv_event(&mut rx).await {
            DriverEvent::TextDelta { text: chunk } => text.push_str(&chunk),
            DriverEvent::TurnFinished { ok, .. } => {
                finished_ok = ok;
                break;
            }
            _ => {}
        }
    }
    assert!(finished_ok, "回合应正常完成");
    assert_eq!(text, "最后一段关键回复", "EOF 前入队的尾部回复绝不能丢失");
}

#[tokio::test]
async fn dropping_acp_session_closes_conn_and_breaks_pump_state_cycle() {
    let (session, mut rx, _peer) = setup_session(PermissionMode::Auto).await;
    let rpc = Arc::clone(
        &session
            .state
            .conn
            .get()
            .await
            .expect("live conn installed")
            .rpc,
    );
    let weak_state = Arc::downgrade(&session.state);

    // 直接 drop 会话（不调用 stop()），验证底层 RPC 关闭且 AcpState 与 pump_inbound 强引用环释放。
    drop(session);

    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {}
    })
    .await
    .expect("drop 后 AcpState 与入站泵必须在有界时间内彻底退出");
    assert!(rpc.is_closed(), "drop 后底层 ACP JSON-RPC 通道必须关闭");
    assert!(weak_state.upgrade().is_none(), "AcpState 不得残留强引用环");
}
