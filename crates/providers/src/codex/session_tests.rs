use super::*;
use crate::codex::turn::run_compact_with_live;
use crate::test_support::{TestPeer, recv_event};
use mesh_protocol::ErrorCode;

#[tokio::test]
async fn compact_cancelled_during_handshake_cannot_send_into_next_turn() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let ready = session.state.ready_gate.lock().await;
    let first = session.begin_turn_state().await.expect("压缩");
    let task = run_compact(Arc::clone(&session.state), first);
    tokio::pin!(task);
    // 首次轮询必须阻塞在握手锁上，随后打断并确认压缩任务立刻退出收尾（无需等握手锁释放）。
    tokio::select! { biased;
        _ = &mut task => panic!("压缩未等待握手"),
        _ = std::future::ready(()) => {}
    }
    session.interrupt().await.expect("打断");
    tokio::time::timeout(Duration::from_secs(1), &mut task)
        .await
        .expect("握手期打断后压缩任务必须立即退出");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            interrupted: true,
            ..
        })
    ));
    let next = session.begin_turn_state().await.expect("下一轮");
    drop(ready);
    let live = session.state.conn.get_alive().await.expect("连接");
    live.rpc.notify("marker", json!({})).await.expect("标记");
    assert_eq!(peer.recv().await["method"], "marker");
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn late_compact_failure_cannot_finish_new_turn() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let first = session.begin_turn_state().await.expect("压缩");
    let task = tokio::spawn(run_compact(Arc::clone(&session.state), first));
    let req = peer.recv().await;
    assert_eq!(req["method"], "thread/compact/start");
    // 尚未拿到 turnId 的压缩被打断时，必须先摘槽关停已绑定连接再收尾，防止孤儿压缩占位。
    session.interrupt().await.expect("打断");
    assert!(
        live.rpc.is_closed(),
        "打断未绑定 turnId 的压缩必须关停孤儿连接"
    );
    let mut saw_finish = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(
            ev,
            DriverEvent::TurnFinished {
                interrupted: true,
                ..
            }
        ) {
            saw_finish = true;
        }
    }
    assert!(saw_finish);
    let next = session.begin_turn_state().await.expect("下一轮");
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("旧任务退出")
        .expect("正常退出");
    session.state.finish_turn(first, false, false, None).await;
    assert!(session.state.flags.running(next));
    assert!(events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn slow_turn_start_on_busy_machine_still_runs() {
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    session
        .send_turn(TurnInput::text("你好"))
        .await
        .expect("发起轮次");
    let request = peer.recv().await;
    assert_eq!(request["method"], "turn/start");
    // 让开轮协程先进入等待，再把虚拟时钟推过旧的 20 秒限制。
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(session.state.flags.is_active() && !live.rpc.is_closed());
    peer.send(&json!({"id": request["id"], "result": {"turn": {"id": "turn-1"}}}))
        .await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while session.state.active_turn_id.lock().await.as_deref() != Some("turn-1") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("迟到的开轮回执应被接受");
}

#[tokio::test]
async fn interrupt_during_turn_start_roundtrip_finishes_immediately_and_closes_orphan() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    session
        .send_turn(TurnInput::text("你好"))
        .await
        .expect("发起轮次");

    let start_req = peer.recv().await;
    assert_eq!(start_req["method"], "turn/start");

    // `turn/start` 往返窗口内点击停止：start_turn 监听 wait_cancelled 立即摘槽关停连接并收尾。
    session.interrupt().await.expect("窗口内打断");

    let mut saw_finish = false;
    for _ in 0..3 {
        match recv_event(&mut events).await {
            DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                error: None,
                ..
            } => {
                saw_finish = true;
                break;
            }
            DriverEvent::ProcessStateChanged { alive: false } => {}
            other => panic!("意外事件: {other:?}"),
        }
    }
    assert!(saw_finish);
    assert!(live.rpc.is_closed(), "窗口期打断必须关停孤儿连接");
    assert!(!session.state.flags.is_active());
}

async fn begin_active_turn(session: &CodexSession) {
    let turn_gen = session.begin_turn_state().await.expect("开始轮次");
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
async fn answer_steer(peer: &mut TestPeer, body: Value) -> Value {
    let req = peer.recv().await;
    assert_eq!(req["method"], "turn/steer");
    assert_eq!(req["params"]["expectedTurnId"], "turn-1");
    let mut frame = json!({ "jsonrpc": "2.0", "id": req["id"] });
    frame
        .as_object_mut()
        .expect("响应对象")
        .extend(body.as_object().expect("响应体").clone());
    peer.send(&frame).await;
    req
}

#[tokio::test]
async fn steer_explicit_rpc_rejection_maps_to_unsupported_so_it_falls_back_to_queue() {
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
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
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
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

#[tokio::test]
async fn start_drains_more_than_channel_capacity_then_replays_only_bound_turn() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    session.send_turn(TurnInput::text("你好")).await.unwrap();
    let start = peer.recv().await;
    // 同一线程先送入超过两级有界队列总容量的旧轮通知，再送本轮正文、完成和启动回执。
    let stale = json!({"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"old","delta":"旧"}});
    for _ in 0..1100 {
        peer.send(&stale).await;
    }
    for (thread, turn, text) in [
        ("foreign", "new", "外"),
        ("t", "new", "甲"),
        ("t", "old", "迟"),
        ("t", "new", "乙"),
    ] {
        peer.send(&json!({"method":"item/agentMessage/delta","params":{"threadId":thread,"turnId":turn,"delta":text}}))
            .await;
    }
    peer.send(&json!({"method":"turn/completed","params":{"threadId":"t","turn":{"id":"new","status":"completed"}}}))
        .await;
    peer.send(&json!({"id":start["id"],"result":{"turn":{"id":"new"}}}))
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
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let turn_gen = session.begin_turn_state().await.unwrap();
    session.state.compacting.store(true, Ordering::SeqCst);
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
        let req = peer.recv().await;
        assert_eq!(req["method"], "turn/interrupt");
        assert_eq!(req["params"]["turnId"], "compact");
        peer.send(&json!({"id":req["id"],"error":{"code":-32000,"message":"已结束"}}))
            .await;
    };
    let (res, ()) = tokio::join!(session.interrupt(), answer);
    res.unwrap();
    assert!(
        live.rpc.is_closed(),
        "turn/interrupt 失败时必须摘槽关停连接"
    );
    let mut saw_finish = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(
            ev,
            DriverEvent::TurnFinished {
                interrupted: true,
                ..
            }
        ) {
            saw_finish = true;
        }
    }
    assert!(saw_finish);
}

#[tokio::test]
async fn cancelled_turn_answers_reverse_requests_without_publishing_them() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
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
        peer.send(&json!({"id":id,"method":method,"params":{"threadId":"t","turnId":"turn-1","prompt":"继续？"}}))
            .await;
        let response = peer.recv().await;
        assert_eq!(response["id"], id);
        assert_eq!(response["result"], reply);
    }
    assert!(events.try_recv().is_err());
    assert!(session.state.approvals.is_empty().await && session.state.questions.is_empty().await);
}

#[tokio::test]
async fn concurrent_set_model_serializes_service_tier_and_converges_on_latest_fast() {
    let (session, _events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let session = Arc::new(session);

    // 先触发 fast=true 并卡在首条 RPC，随后并发切回 fast=false，最终落盘到服务端的值必须为 "default"。
    let s1 = Arc::clone(&session);
    let t1 = tokio::spawn(async move { s1.set_model("default", None, true, false, None).await });

    let req1 = peer.recv().await;
    assert_eq!(req1["method"], "thread/settings/update");
    assert_eq!(req1["params"]["serviceTier"], "fast");

    let s2 = Arc::clone(&session);
    let t2 = tokio::spawn(async move { s2.set_model("default", None, false, false, None).await });
    tokio::task::yield_now().await;

    peer.send(&json!({ "id": req1["id"], "result": {} })).await;
    let req2 = peer.recv().await;
    assert_eq!(req2["method"], "thread/settings/update");
    assert_eq!(req2["params"]["serviceTier"], "default");
    peer.send(&json!({ "id": req2["id"], "result": {} })).await;

    t1.await.unwrap().unwrap();
    t2.await.unwrap().unwrap();
    assert!(!session.state.selection.lock().await.fast);
}

#[tokio::test]
async fn compact_disconnected_before_bind_turn_always_finishes_turn() {
    let (session, mut events, _peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state().await.expect("开始压缩");

    // 模拟 ensure_ready 返回 live 后、bind_turn 前发生 thread/closed 摘槽。
    crate::codex::inbound::handle_thread_closed(&session.state, &live.rpc).await;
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
        session.begin_turn_state().await.is_ok(),
        "后续新轮次不得被悬空压缩锁死"
    );
}

#[tokio::test]
async fn compact_cancelled_right_before_bind_turn_finishes_as_interrupted() {
    let (session, mut events, _peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state().await.expect("开始压缩");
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
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state().await.expect("开始压缩");
    let task = tokio::spawn({
        let state = Arc::clone(&session.state);
        let live = Arc::clone(&live);
        async move { run_compact_with_live(&state, turn_gen, live).await }
    });
    let req = peer.recv().await;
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
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let first = session.begin_turn_state().await.expect("开始压缩");
    let task = tokio::spawn({
        let state = Arc::clone(&session.state);
        let live = Arc::clone(&live);
        async move { run_compact_with_live(&state, first, live).await }
    });
    let req = peer.recv().await;
    assert_eq!(req["method"], "thread/compact/start");
    session.interrupt().await.expect("打断");
    let mut saw_finish = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(
            ev,
            DriverEvent::TurnFinished {
                interrupted: true,
                ..
            }
        ) {
            saw_finish = true;
        }
    }
    assert!(saw_finish);
    peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
        .await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("压缩退出")
        .expect("无 panic");
    assert!(live.rpc.is_closed(), "取消后收到 Ok 回执必须关停连接");
}

#[tokio::test]
async fn compact_normal_turn_completed_before_rpc_ack_keeps_connection_alive() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    let live = session.state.conn.get().await.expect("连接");
    let turn_gen = session.begin_turn_state().await.expect("开始压缩");
    let task = tokio::spawn({
        let state = Arc::clone(&session.state);
        let live = Arc::clone(&live);
        async move { run_compact_with_live(&state, turn_gen, live).await }
    });
    let req = peer.recv().await;
    assert_eq!(req["method"], "thread/compact/start");

    // 模拟 app-server 先推送正常 turn/completed 完成本轮，随后才回发 thread/compact/start 的 Ok 回执。
    session.state.finish_turn(turn_gen, true, false, None).await;
    assert!(!session.state.flags.was_cancelled(turn_gen));
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            ..
        })
    ));

    peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
        .await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("压缩退出")
        .expect("无 panic");
    assert!(
        !live.rpc.is_closed(),
        "正常先到达的 turn/completed 绝不能误杀存活 app-server"
    );
    assert!(session.state.conn.get_alive().await.is_some());
}

#[tokio::test]
async fn interrupt_ok_triggers_cancel_grace_and_missing_bin_maps_provider_unavailable() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    session.set_cancel_grace_for_test(Duration::from_millis(25));
    begin_active_turn(&session).await;
    let live = session.state.conn.get().await.expect("连接");

    // turn/interrupt 返回 Ok 但 CLI 忽略中断不发 turn/completed，cancel_grace 看门狗必须强停收尾。
    let answer = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "turn/interrupt");
        peer.send(&json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }))
            .await;
    };
    let (res, ()) = tokio::join!(session.interrupt(), answer);
    res.expect("interrupt");

    let mut saw_finish = false;
    for _ in 0..3 {
        match recv_event(&mut events).await {
            DriverEvent::TurnFinished {
                ok: false,
                interrupted: true,
                error: None,
                ..
            } => {
                saw_finish = true;
                break;
            }
            DriverEvent::ProcessStateChanged { alive: false } => {}
            other => panic!("意外事件: {other:?}"),
        }
    }
    assert!(saw_finish);
    assert!(live.rpc.is_closed(), "cancel_grace 超时必须关停无响应连接");

    // 缺失 CLI 二进制发送轮次时必须回报 ErrorCode::ProviderUnavailable。
    let (missing_session, mut missing_rx) = CodexSession::open(
        PathBuf::from("/nonexistent/meshagent-missing-codex"),
        SessionLaunchSpec {
            cwd: std::env::temp_dir(),
            model: "default".into(),
            context_tier: None,
            effort: None,
            fast: false,
            thinking: false,
            permission: PermissionMode::Auto,
            external_id: None,
            mcp_servers: Vec::new(),
            auto_compact: None,
            claude_cache_ttl: None,
            system_prompt: None,
        },
        Arc::new(CodexQuotaCache::default()),
    )
    .expect("open");
    missing_session
        .send_turn(TurnInput::text("ping"))
        .await
        .expect("send_turn");
    match recv_event(&mut missing_rx).await {
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(err),
            ..
        } => assert_eq!(err.code, ErrorCode::ProviderUnavailable),
        other => panic!("期望 ProviderUnavailable，实际 {other:?}"),
    }
}

#[tokio::test]
async fn multi_question_preserves_native_values_without_description() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("t").await;
    begin_active_turn(&session).await;
    peer.send(&json!({"id":92,"method":"item/tool/requestUserInput","params":{"threadId":"t","turnId":"turn-1","questions":[
        {"id":"mode","question":"模式","options":[{"label":"全量","description":"流程：\n1. 检查\n2. 打包"}]},
        {"id":"publish","question":"是否发布","options":["否"]}
    ]}})).await;
    let DriverEvent::QuestionRequested {
        question_id, items, ..
    } = recv_event(&mut events).await
    else {
        panic!()
    };
    assert_eq!(
        items[0].options[0].description.as_deref(),
        Some("流程：\n1. 检查\n2. 打包")
    );
    let answer = [
        crate::question::answer("q-1", &["opt-0"], ""),
        crate::question::answer("q-0", &["opt-0"], ""),
    ];
    assert!(
        session
            .respond_question(&question_id, &[answer[0].clone(), answer[0].clone()])
            .await
            .is_err()
    );
    session
        .respond_question(&question_id, &answer)
        .await
        .expect("answer");
    let response = peer.recv().await;
    assert_eq!(
        response["result"]["answers"],
        json!({"mode":{"answers":["全量"]},"publish":{"answers":["否"]}})
    );
}

#[tokio::test]
async fn warm_up_retires_deferred_override_before_handoff() {
    let (mut state, events) = CodexState::for_test();
    state.bin = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let (session, _events, _peer) = CodexSession::attach_duplex_for_test(state, events, "t").await;
    let live = session.state.conn.get().await.expect("连接");
    session
        .set_model("model-a", Some("high"), false, false, None)
        .await
        .expect("原模型");
    live.record_override(Some("model-a".into()), Some("high".into()))
        .await;
    assert!(session.ready_for_turn().await);
    session.begin_turn_for_test("turn").await;
    session
        .set_model("default", None, false, false, None)
        .await
        .expect("恢复默认");
    session.warm_up().await.expect("本轮继续使用旧连接");
    assert!(!live.rpc.is_closed());
    let turn = session.state.flags.current().expect("活跃轮次");
    session.state.finish_turn(turn, true, false, None).await;
    assert!(!session.ready_for_turn().await);
    // 重建时二进制不可用，须在 Hub 组装交接前暴露失败。
    assert!(session.warm_up().await.is_err());
    assert!(live.rpc.is_closed());
}
