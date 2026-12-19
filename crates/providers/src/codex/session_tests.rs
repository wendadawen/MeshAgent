use super::*;
use crate::codex::conn::LiveCodex;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

async fn setup() -> (
    CodexSession,
    mpsc::UnboundedReceiver<DriverEvent>,
    BufReader<DuplexStream>,
) {
    let (state, events) = CodexState::for_test();
    let (io, peer) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(io);
    let (ch, frames) = NdjsonChannel::from_streams(w, r);
    let (rpc, inbound) = JsonRpcClient::new(ch, frames);
    let rpc = Arc::new(rpc);
    let state = Arc::new(state);
    tokio::spawn(crate::codex::conn::pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound,
    ));
    state
        .conn
        .set(Arc::new(LiveCodex {
            rpc,
            thread_id: "t".into(),
        }))
        .await;
    (CodexSession { state }, events, BufReader::new(peer))
}

async fn receive(peer: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), peer.read_line(&mut line))
        .await
        .expect("等待请求超时")
        .expect("读取请求");
    serde_json::from_str(&line).expect("请求格式")
}

#[tokio::test]
async fn compact_cancelled_during_handshake_cannot_send_into_next_turn() {
    let (session, mut events, mut peer) = setup().await;
    let ready = session.state.ready_gate.lock().await;
    let first = session.begin_turn_state(true).await.expect("压缩");
    let task = run_compact(Arc::clone(&session.state), first);
    tokio::pin!(task);
    // 首次轮询必须阻塞在握手锁上，随后打断并开新轮。
    tokio::select! { biased;
        _ = &mut task => panic!("压缩未等待握手"),
        _ = std::future::ready(()) => {}
    }
    session.interrupt().await.expect("打断");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let next = session.begin_turn_state(false).await.expect("下一轮");
    drop(ready);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("过期任务退出");
    let live = session.state.conn.get_alive().await.expect("连接");
    live.rpc.notify("marker", json!({})).await.expect("标记");
    assert_eq!(receive(&mut peer).await["method"], "marker");
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn late_compact_failure_cannot_finish_new_turn() {
    let (session, mut events, mut peer) = setup().await;
    let first = session.begin_turn_state(true).await.expect("压缩");
    let task = tokio::spawn(run_compact(Arc::clone(&session.state), first));
    let req = receive(&mut peer).await;
    assert_eq!(req["method"], "thread/compact/start");
    session.interrupt().await.expect("打断");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let next = session.begin_turn_state(false).await.expect("下一轮");
    let err = json!({"id":req["id"], "error":{"code":-32000,"message":"压缩失败"}});
    peer.get_mut()
        .write_all(format!("{err}\n").as_bytes())
        .await
        .expect("错误回包");
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("旧任务退出")
        .expect("正常退出");
    session.state.finish_turn(first, false, false, None).await;
    let live = session.state.conn.get().await.expect("连接");
    assert!(!live.rpc.is_closed(), "远端明确拒绝压缩不得关停连接");
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn interrupt_during_turn_start_roundtrip_finishes_on_interrupt_error() {
    let (session, mut events, mut peer) = setup().await;
    session
        .send_turn(TurnInput::text("你好"))
        .await
        .expect("发起轮次");

    let start_req = receive(&mut peer).await;
    assert_eq!(start_req["method"], "turn/start");

    // `turn/start` 往返窗口内尚未拿到 turnId 时触发打断，仅标记取消，留待拿到 turnId 后补发。
    session.interrupt().await.expect("窗口内打断");
    assert!(events.try_recv().is_err());

    let start_ok = json!({
        "jsonrpc": "2.0",
        "id": start_req["id"],
        "result": { "turn": { "id": "turn-42" } }
    });
    peer.get_mut()
        .write_all(format!("{start_ok}\n").as_bytes())
        .await
        .expect("回发 turn/start");

    let int_req = receive(&mut peer).await;
    assert_eq!(int_req["method"], "turn/interrupt");
    assert_eq!(int_req["params"]["threadId"], "t");
    assert_eq!(int_req["params"]["turnId"], "turn-42");

    // 补发的 `turn/interrupt` 返回错误时必须兜底收尾，不得卡死活跃态。
    let int_err = json!({
        "jsonrpc": "2.0",
        "id": int_req["id"],
        "error": { "code": -32000, "message": "turn already finished" }
    });
    peer.get_mut()
        .write_all(format!("{int_err}\n").as_bytes())
        .await
        .expect("回发 turn/interrupt 错误");

    let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("不得吞错卡死")
        .expect("事件通道");
    assert!(matches!(
        ev,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    assert!(!session.state.flags.is_active());
}

async fn begin_active_turn(session: &CodexSession) {
    let turn_gen = session.begin_turn_state(false).await.expect("开始轮次");
    let live = session.state.conn.get().await.expect("连接");
    assert!(
        session
            .state
            .conn
            .bind_turn(&live, &session.state.flags, turn_gen)
            .await
            .is_some()
    );
    *session.state.active_turn_id.lock().await = Some("turn-1".into());
}

/// 对挂起的 `turn/steer` 请求回发一帧响应，返回该请求供断言。
async fn answer_steer(peer: &mut BufReader<DuplexStream>, body: Value) -> Value {
    let req = receive(peer).await;
    assert_eq!(req["method"], "turn/steer");
    assert_eq!(req["params"]["expectedTurnId"], "turn-1");
    let mut frame = json!({ "jsonrpc": "2.0", "id": req["id"] });
    frame
        .as_object_mut()
        .expect("响应对象")
        .extend(body.as_object().expect("响应体").clone());
    peer.get_mut()
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .expect("回发 turn/steer 响应");
    req
}

#[tokio::test]
async fn steer_explicit_rpc_rejection_maps_to_unsupported_so_it_falls_back_to_queue() {
    let (session, _events, mut peer) = setup().await;
    begin_active_turn(&session).await;
    let input = TurnInput::text("改成 B 方案");
    let rejection = json!({ "error": { "code": -32000, "message": "expected turn mismatch" } });
    let (result, _) = tokio::join!(session.steer(&input), answer_steer(&mut peer, rejection));
    assert!(
        matches!(result, Err(ProviderError::Unsupported(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn steer_acknowledged_succeeds_and_closed_channel_keeps_original_error() {
    let (session, _events, mut peer) = setup().await;
    begin_active_turn(&session).await;
    let input = TurnInput::text("补充要求");
    let ack = json!({ "result": { "turnId": "turn-1" } });
    let (result, _) = tokio::join!(session.steer(&input), answer_steer(&mut peer, ack));
    assert!(result.is_ok(), "{result:?}");

    // 连接已断开时无法确认服务端是否收到，必须保留原错误而不是误降级为排队重发。
    let live = session.state.conn.get().await.expect("连接");
    live.rpc.shutdown().await;
    let result = session.steer(&input).await;
    assert!(
        matches!(result, Err(ProviderError::Process(_))),
        "{result:?}"
    );
}

async fn send(peer: &mut BufReader<DuplexStream>, value: Value) {
    tokio::time::timeout(
        Duration::from_secs(2),
        peer.get_mut().write_all(format!("{value}\n").as_bytes()),
    )
    .await
    .expect("写入入站帧超时")
    .unwrap();
}

#[tokio::test]
async fn start_drains_more_than_channel_capacity_then_replays_only_bound_turn() {
    let (session, mut events, mut peer) = setup().await;
    session.send_turn(TurnInput::text("你好")).await.unwrap();
    let start = receive(&mut peer).await;
    // 同一线程先送入超过两级有界队列总容量的旧轮通知，再送本轮正文、完成和启动回执。
    let stale = json!({"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"old","delta":"旧"}});
    for _ in 0..1100 {
        send(&mut peer, stale.clone()).await;
    }
    for (thread, turn, text) in [
        ("foreign", "new", "外"),
        ("t", "new", "甲"),
        ("t", "old", "迟"),
        ("t", "new", "乙"),
    ] {
        send(&mut peer, json!({"method":"item/agentMessage/delta","params":{"threadId":thread,"turnId":turn,"delta":text}})).await;
    }
    send(
        &mut peer,
        json!({"method":"turn/completed","params":{"threadId":"t","turn":{"id":"new"}}}),
    )
    .await;
    send(
        &mut peer,
        json!({"id":start["id"],"result":{"turn":{"id":"new"}}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        for expected in ["甲", "乙"] {
            assert!(matches!(events.recv().await, Some(DriverEvent::TextDelta { text }) if text == expected));
        }
        assert!(matches!(events.recv().await, Some(DriverEvent::TurnFinished {ok:true,..})));
    }).await.expect("回执被通知堵住");
    assert!(!session.state.flags.is_active());
}

#[tokio::test]
async fn bound_compact_uses_native_interrupt() {
    let (session, mut events, mut peer) = setup().await;
    let turn_gen = session.begin_turn_state(true).await.unwrap();
    let live = session.state.conn.get().await.expect("连接");
    assert!(
        session
            .state
            .conn
            .bind_turn(&live, &session.state.flags, turn_gen)
            .await
            .is_some()
    );
    *session.state.active_turn_id.lock().await = Some("compact".into());
    let answer = async {
        let req = receive(&mut peer).await;
        assert_eq!(req["method"], "turn/interrupt");
        assert_eq!(req["params"]["turnId"], "compact");
        send(
            &mut peer,
            json!({"id":req["id"],"error":{"code":-32000,"message":"已结束"}}),
        )
        .await;
    };
    let (res, ()) = tokio::join!(session.interrupt(), answer);
    res.unwrap();
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
}

#[tokio::test]
async fn cancelled_turn_answers_reverse_requests_without_publishing_them() {
    let (session, mut events, mut peer) = setup().await;
    begin_active_turn(&session).await;
    session.state.flags.mark_cancelled();
    for (id, method, reply) in [
        (
            91,
            "item/commandExecution/requestApproval",
            json!({"decision":"cancel"}),
        ),
        (92, "item/tool/requestUserInput", json!({"answers":{}})),
    ] {
        send(&mut peer, json!({"id":id,"method":method,"params":{"threadId":"t","turnId":"turn-1","prompt":"继续？"}})).await;
        let response = receive(&mut peer).await;
        assert_eq!(response["id"], id);
        assert_eq!(response["result"], reply);
    }
    assert!(events.try_recv().is_err());
    assert!(session.state.approvals.is_empty().await && session.state.questions.is_empty().await);
}

#[tokio::test]
async fn concurrent_set_model_serializes_service_tier_and_converges_on_latest_fast() {
    let (session, _events, mut peer) = setup().await;
    let session = Arc::new(session);

    // 先触发 fast=true 并卡在首条 RPC，随后并发切回 fast=false，最终落盘到服务端的值必须为 "default"。
    let s1 = Arc::clone(&session);
    let t1 = tokio::spawn(async move { s1.set_model("default", None, true, false, None).await });

    let req1 = receive(&mut peer).await;
    assert_eq!(req1["method"], "thread/settings/update");
    assert_eq!(req1["params"]["serviceTier"], "fast");

    let s2 = Arc::clone(&session);
    let t2 = tokio::spawn(async move { s2.set_model("default", None, false, false, None).await });
    tokio::task::yield_now().await;

    send(&mut peer, json!({ "id": req1["id"], "result": {} })).await;
    let req2 = receive(&mut peer).await;
    assert_eq!(req2["method"], "thread/settings/update");
    assert_eq!(req2["params"]["serviceTier"], "default");
    send(&mut peer, json!({ "id": req2["id"], "result": {} })).await;

    t1.await.unwrap().unwrap();
    t2.await.unwrap().unwrap();
    assert!(!*session.state.fast.lock().await);
}

#[tokio::test]
async fn compact_disconnected_before_bind_turn_always_finishes_turn() {
    let (session, mut events, _peer) = setup().await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state(true).await.expect("开始压缩");

    // 模拟 ensure_ready 返回 live 后、bind_turn 前发生 thread/closed 摘槽。
    crate::codex::conn::handle_thread_closed(&session.state, &live.rpc).await;
    assert!(
        session.state.flags.is_active(),
        "未绑定连接前摘槽不会收尾该轮，需由 run_compact 兜底收尾"
    );

    run_compact_with_live(&session.state, turn_gen, live).await;

    let mut finished = None;
    while let Ok(ev) = events.try_recv() {
        if let DriverEvent::TurnFinished {
            ok,
            interrupted,
            error,
            ..
        } = ev
        {
            finished = Some((ok, interrupted, error));
        }
    }
    let (ok, interrupted, error) = finished.expect("压缩断流必须发出 TurnFinished");
    assert!(!ok);
    assert!(!interrupted);
    assert_eq!(error.expect("应携带退出错误").code, ErrorCode::AgentExited);
    assert!(!session.state.flags.is_active());
    assert!(!session.state.compacting.load(Ordering::SeqCst));
    assert!(
        session.begin_turn_state(false).await.is_ok(),
        "后续新轮次不得被悬空压缩锁死"
    );
}

#[tokio::test]
async fn compact_cancelled_right_before_bind_turn_finishes_as_interrupted() {
    let (session, mut events, _peer) = setup().await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state(true).await.expect("开始压缩");
    assert_eq!(session.state.flags.mark_cancelled(), Some(turn_gen));

    run_compact_with_live(&session.state, turn_gen, live).await;

    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        })
    ));
    assert!(!session.state.flags.is_active());
    assert!(!session.state.compacting.load(Ordering::SeqCst));
}

#[tokio::test]
async fn compact_local_failure_shuts_down_orphan_connection() {
    let (session, mut events, mut peer) = setup().await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state(true).await.expect("开始压缩");
    let task = tokio::spawn({
        let state = Arc::clone(&session.state);
        let live = Arc::clone(&live);
        async move { run_compact_with_live(&state, turn_gen, live).await }
    });
    let req = receive(&mut peer).await;
    assert_eq!(req["method"], "thread/compact/start");
    // 关闭对端触发本地断链（RpcFailure::Local），必须关停连接防孤儿压缩残留。
    drop(peer);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("压缩退出")
        .expect("无 panic");
    assert!(live.rpc.is_closed(), "本地失败后必须关停孤儿压缩连接");
    let mut saw_finish = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, DriverEvent::TurnFinished { ok: false, .. }) {
            saw_finish = true;
        }
    }
    assert!(saw_finish);
}

#[tokio::test]
async fn compact_ok_after_interrupt_shuts_down_orphan_connection() {
    let (session, mut events, mut peer) = setup().await;
    let live = session.state.conn.get().await.expect("连接");
    let first = session.begin_turn_state(true).await.expect("开始压缩");
    let task = tokio::spawn({
        let state = Arc::clone(&session.state);
        let live = Arc::clone(&live);
        async move { run_compact_with_live(&state, first, live).await }
    });
    let req = receive(&mut peer).await;
    assert_eq!(req["method"], "thread/compact/start");
    session.interrupt().await.expect("打断");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let ok = json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} });
    peer.get_mut()
        .write_all(format!("{ok}\n").as_bytes())
        .await
        .expect("回发 ok");
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("压缩退出")
        .expect("无 panic");
    assert!(live.rpc.is_closed(), "取消后收到 Ok 回执必须关停连接");
}
