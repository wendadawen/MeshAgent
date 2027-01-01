use super::*;
use crate::traits::TurnInput;

#[tokio::test]
async fn duplicate_results_cannot_end_next_turn_before_or_after_send() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .send_turn(TurnInput::text("甲"))
        .await
        .expect("甲轮");
    assert_eq!(peer.recv().await["type"], "user");
    let first = state.flags.current().expect("甲轮轮号");
    let old = json!({"type":"result", "uuid":"result-a"});
    handle_inbound_message(&state, &ch, &old).await;
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished { ok: true, .. })
    ));

    let ready = state.ready_gate.lock().await;
    session
        .send_turn(TurnInput::text("乙"))
        .await
        .expect("乙轮");
    let second = state.flags.current().expect("乙轮轮号");
    assert!(second > first);
    // 采集进程基线前即使没有原生唯一标识，也不能收尾。
    handle_inbound_message(&state, &ch, &json!({"type":"result", "result":"迟到"})).await;
    handle_inbound_message(&state, &ch, &old).await;
    assert!(state.flags.running(second));
    drop(ready);
    assert_eq!(peer.recv().await["type"], "user");
    // 过时的 finish_turn(first) 不得误结乙轮；但新轮次复用同 uuid 时须正常收尾防永久挂死（V50-628）。
    state.finish_turn(first, false, true, None, None).await;
    assert!(state.flags.running(second));
    assert!(events.try_recv().is_err());
    handle_inbound_message(&state, &ch, &old).await;
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished { ok: true, .. })
    ));
    assert!(!state.flags.is_active());
}

#[tokio::test]
async fn obsolete_background_task_does_not_write_user_input() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, _inbound, mut peer) = duplex_ndjson(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let ready = state.ready_gate.lock().await;
    session
        .send_turn(TurnInput::text("过期输入"))
        .await
        .expect("甲轮");
    let old = state.flags.current().expect("甲轮轮号");
    state.finish_turn(old, false, true, None, None).await;
    session
        .send_turn(TurnInput::text("有效输入"))
        .await
        .expect("乙轮");
    drop(ready);
    let frame = peer.recv().await;
    assert!(frame.to_string().contains("有效输入"));
    assert_eq!(Some(*state.sent_turn.lock().await), state.flags.current());
}

#[tokio::test]
async fn install_channel_records_applied_state_and_activates_pump() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, inbound, _peer) = duplex_ndjson(1024);
    let (activate, pump) = spawn_gated_pump(&state, &ch, inbound);
    let installed = state
        .install_channel(LaunchedChannel {
            channel: Arc::clone(&ch),
            activate_tx: activate,
            model: "opus[1m]".into(),
            target_rev: 0,
            target: ModelTarget {
                model: "opus".into(),
                context_tier: Some("1m".into()),
                effort: Some("high".into()),
                fast: true,
                thinking: true,
            },
            reset_reason: None,
        })
        .await
        .expect("安装");
    assert!(Arc::ptr_eq(&installed, &ch));
    assert!(state.channel.is_current(&ch).await);
    {
        let m = state.model_state.lock().await;
        assert_eq!(m.applied_model.as_deref(), Some("opus[1m]"));
        assert_eq!(m.applied_effort.as_deref(), Some("high"));
        assert_eq!(m.applied_fast, Some(true));
        assert_eq!(m.applied_thinking, Some(true));
    }
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ProcessStateChanged { alive: true })
    ));
    ch.shutdown().await;
    wait_pump(pump).await;
}

#[tokio::test]
async fn set_model_during_active_turn_defers_control_frame_to_next_turn() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, inbound, mut peer) = duplex_ndjson(8192);
    let pump = spawn_activated_pump(&state, &ch, inbound);
    state.channel.set(Arc::clone(&ch)).await;
    state.model_state.lock().await.applied_model = Some("sonnet".into());
    let session = ClaudeSession::from_state(Arc::clone(&state));

    session
        .send_turn(TurnInput::text("甲轮"))
        .await
        .expect("发起甲轮");
    assert_eq!(peer.recv().await["type"], "user");

    // 活跃轮中仅更新内存目标，绝不发同步 set_model 控制帧阻塞当前轮。
    session
        .set_model("opus", None, false, false, Some("1m"))
        .await
        .expect("活跃轮切模型应直接返回");
    {
        let m = state.model_state.lock().await;
        assert_eq!(m.model, "opus");
        assert_eq!(m.context_tier.as_deref(), Some("1m"));
        assert_eq!(m.applied_model.as_deref(), Some("sonnet"));
    }

    peer.send(&json!({ "type": "result", "uuid": "r1" })).await;
    let finished = recv_event(&mut events).await;
    assert!(matches!(
        finished,
        DriverEvent::TurnFinished { ok: true, .. }
    ));

    // 下一轮 ensure_channel 必须先下发 set_model，再发送新用户输入。
    session
        .send_turn(TurnInput::text("乙轮"))
        .await
        .expect("发起乙轮");
    let ctrl = peer.recv().await;
    assert_eq!(ctrl["type"], "control_request");
    assert_eq!(ctrl["request"]["subtype"], "set_model");
    assert_eq!(ctrl["request"]["model"], "opus[1m]");
    peer.send(&json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": ctrl["request_id"] }
    }))
    .await;
    let user = peer.recv().await;
    assert_eq!(user["type"], "user");
    assert!(user.to_string().contains("乙轮"));
    assert_eq!(
        state.model_state.lock().await.applied_model.as_deref(),
        Some("opus[1m]")
    );

    ch.shutdown().await;
    wait_pump(pump).await;
}

#[tokio::test]
async fn cancelled_initializer_closes_unactivated_channel() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (channel, inbound, _peer) = duplex_ndjson(1024);
    let (activate, pump) = spawn_gated_pump(&state, &channel, inbound);
    drop(activate);
    wait_pump(pump).await;
    assert!(channel.is_closed());
}

#[tokio::test]
async fn failed_initialize_write_reports_missing_resume_from_stderr() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, Some("old"));
    let (channel, _inbound, _peer) = duplex_ndjson(1024);
    channel
        .stderr_handle()
        .lock()
        .await
        .extend_from_slice(b"session not found");
    channel.shutdown().await;
    let err = state
        .send_control(&channel, json!({"subtype":"initialize"}))
        .await
        .unwrap_err();
    assert!(resume_session_missing(&err));
    assert!(
        state
            .control_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

#[tokio::test]
async fn old_channel_exit_keeps_new_turn_and_new_conn_pending_requests() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Ask, None);
    let (old_ch, old_inbound, _old_peer) = duplex_ndjson(1024);
    let (new_ch, _new_inbound, _new_peer) = duplex_ndjson(1024);

    // 安装旧通道后模拟新轮 T2 绑定到新代号 99，且分别在旧/新通道挂起审批与提问。
    state.channel.set(Arc::clone(&old_ch)).await;
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    assert!(state.flags.bind_conn(t2, 99));

    let approval = |ch: &Arc<NdjsonChannel>, id: &str| PendingApproval {
        channel: Arc::clone(ch),
        request_id: id.into(),
        input: json!({}),
        turn_gen: t2,
    };
    let question = |ch: &Arc<NdjsonChannel>, id: &str| PendingQuestion {
        channel: Arc::clone(ch),
        request_id: id.into(),
        question: crate::question::parse_question_or_prompt(
            &serde_json::json!({"prompt":"k"}),
            None,
        )
        .expect("prompt"),
        input: json!({}),
        turn_gen: t2,
    };
    let _old_a = state
        .approvals
        .insert_if(|| true, approval(&old_ch, "old-a"))
        .await;
    let _new_a = state
        .approvals
        .insert_if(|| true, approval(&new_ch, "new-a"))
        .await;
    let _old_q = state
        .questions
        .insert_if(|| true, question(&old_ch, "old-q"))
        .await;
    let _new_q = state
        .questions
        .insert_if(|| true, question(&new_ch, "new-q"))
        .await;

    let pump = spawn_activated_pump(&state, &old_ch, old_inbound);
    old_ch.shutdown().await;
    wait_pump(pump).await;

    assert!(state.flags.running(t2), "旧通道退出绝不能斩杀新轮 T2");
    assert_drained_count(
        &state.approvals,
        1,
        |item| Arc::ptr_eq(&item.channel, &new_ch),
        "新通道审批不得被旧通道退出误撤",
    )
    .await;
    assert_drained_count(
        &state.questions,
        1,
        |q| Arc::ptr_eq(&q.channel, &new_ch),
        "新通道提问不得被旧通道退出误撤",
    )
    .await;
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}

#[tokio::test]
async fn stale_channel_result_cannot_finish_new_turn_on_replaced_channel() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (old_ch, _old_in, _old_peer) = duplex_ndjson(1024);
    let (new_ch, _new_in, _new_peer) = duplex_ndjson(1024);

    // 旧通道在槽位时先读取到代号，随后切换为新通道并开启绑定到新通道的新轮次。
    state.channel.set(Arc::clone(&old_ch)).await;
    state.channel.set(Arc::clone(&new_ch)).await;
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    assert!(
        state
            .channel
            .bind_turn(&new_ch, &state.flags, t2)
            .await
            .is_some()
    );
    *state.sent_turn.lock().await = t2;

    // 即使直接将旧通道塞回或伪造其滞后 result 帧（其 conn_gen 与 T2 的 owner_conn_gen 不一致），也绝不能结束 T2。
    state.channel.set(Arc::clone(&old_ch)).await;
    let stale_result = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": "stale"
    });
    assert!(handle_inbound_message(&state, &old_ch, &stale_result).await);
    assert!(
        state.flags.running(t2),
        "不匹配 owner_conn_gen 的滞后 result 绝不能终结新轮"
    );
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn interrupt_racing_before_user_frame_reissues_interrupt_after_send() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    // 使用极小双工缓冲让 user 帧写入阶段可与 interrupt 并发交错。
    let (ch, inbound, mut peer) = duplex_ndjson(16);
    state.channel.set(Arc::clone(&ch)).await;
    {
        let mut m = state.model_state.lock().await;
        m.applied_thinking = Some(false);
    }
    let pump = spawn_activated_pump(&state, &ch, inbound);

    let session = ClaudeSession::from_state(Arc::clone(&state));
    // 发送超大 user 帧触发阻塞写入，趁 `sent_turn` 已发布、写入未完成时打断，验证写完后补发 interrupt 帧。
    let big_text = "x".repeat(256);
    session
        .send_turn(TurnInput::text(big_text))
        .await
        .expect("send_turn");
    // 等待 sent_turn 发布（事件通知驱动有界等待，零忙等与固定 sleep）。
    tokio::time::timeout(Duration::from_secs(2), state.wait_sent_turn_nonzero())
        .await
        .expect("等待 sent_turn 发布");

    // 模拟 interrupt() 抢先标记取消（且已在 user 帧之前发过空打断），此时仅靠 send_turn 写完后补发 interrupt。
    let sent_gen = *state.sent_turn.lock().await;
    assert_eq!(state.flags.mark_cancelled(), Some(sent_gen));

    let first = peer.recv().await;
    assert_eq!(first["type"], "user");
    let second = peer.recv().await;
    assert_eq!(second["type"], "control_request");
    assert_eq!(second["request"]["subtype"], "interrupt");

    ch.shutdown().await;
    wait_pump(pump).await;
}

#[test]
fn distinguishes_api_connection_loss_from_other_turn_errors() {
    assert_eq!(
        result_error_with_code(
            "API Error: Stream error: unexpected EOF during chunk size line",
            None,
            &[],
        )
        .code,
        ErrorCode::AgentConnection
    );
    assert_eq!(
        result_error_with_code("API Error: authentication failed", None, &[]).code,
        ErrorCode::TurnFailed
    );
}

#[tokio::test]
async fn control_request_rejects_mismatched_conn_or_sent_turn_and_allows_current() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Ask, None);
    let (old_ch, _old_in, mut old_peer) = duplex_ndjson(4096);
    let (new_ch, _new_in, mut new_peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&new_ch)).await;
    let t1 = state.flags.try_begin_turn().expect("begin T1");
    assert!(
        state
            .channel
            .bind_turn(&new_ch, &state.flags, t1)
            .await
            .is_some()
    );
    let approval_req = json!({
        "type": "control_request",
        "request_id": "req-cross",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "Bash",
            "input": { "command": "ls" }
        }
    });
    // 1. sent_turn 尚未对齐当前轮号：必须拒绝且不得弹出审批。
    handle_inbound_message(&state, &new_ch, &approval_req).await;
    let reply = new_peer.recv().await;
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
    assert!(state.approvals.is_empty().await);
    assert!(events.try_recv().is_err());

    // 2. 非当前槽位连接：必须拒绝且不得弹出审批。
    *state.sent_turn.lock().await = t1;
    handle_inbound_message(&state, &old_ch, &approval_req).await;
    let old_reply = old_peer.recv().await;
    assert_eq!(old_reply["response"]["response"]["behavior"], "deny");
    assert!(state.approvals.is_empty().await);

    // 3. 槽位代号被更新且未重绑（conn_gen != owner_conn_gen）：必须拒绝。
    state.channel.set(Arc::clone(&old_ch)).await;
    handle_inbound_message(&state, &old_ch, &approval_req).await;
    let mismatch_reply = old_peer.recv().await;
    assert_eq!(mismatch_reply["response"]["response"]["behavior"], "deny");
    assert!(state.approvals.is_empty().await);

    // 4. 正常绑定 + sent_turn 对齐 + 未取消：应挂起审批并广播事件。
    assert!(
        state
            .channel
            .bind_turn(&old_ch, &state.flags, t1)
            .await
            .is_some()
    );
    handle_inbound_message(&state, &old_ch, &approval_req).await;
    assert!(!state.approvals.is_empty().await);
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::ApprovalRequested { .. })
    ));
}

#[tokio::test]
async fn claude_interrupt_cancel_grace_handshake_cancel_and_missing_bin_error_code() {
    use crate::claude::session::ClaudeSession;
    use crate::traits::{DriverSession, TurnInput};
    use mesh_protocol::ErrorCode;
    use std::path::PathBuf;

    // 1) 握手锁阻塞期间触发 interrupt() 必须通过 wait_cancelled 立即收尾。
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let ready_hold = state.ready_gate.lock().await;
    session
        .send_turn(TurnInput::text("hello"))
        .await
        .expect("send_turn");
    tokio::task::yield_now().await;
    session.interrupt().await.expect("握手期打断");
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    drop(ready_hold);

    // 2) 发送打断控制帧后若 CLI 无响应不回 result，cancel_grace 看门狗必须兜底摘槽强停。
    let (ch, _inbound, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;
    session.set_cancel_grace_for_test(Duration::from_millis(25));
    session
        .send_turn(TurnInput::text("run"))
        .await
        .expect("send_turn");
    let user_msg = peer.recv().await;
    assert_eq!(user_msg["type"], "user");
    session.interrupt().await.expect("interrupt");
    let int_msg = peer.recv().await;
    assert_eq!(int_msg["request"]["subtype"], "interrupt");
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
    assert!(ch.is_closed(), "cancel_grace 到期后必须关停无响应通道");

    // 3) 缺失 CLI 可执行文件必须映射为 ErrorCode::ProviderUnavailable。
    let (mut bad_state, mut bad_rx) = ClaudeState::for_test(PermissionMode::Auto, None);
    Arc::get_mut(&mut bad_state).expect("unique").bin =
        PathBuf::from("/nonexistent/meshagent-missing-claude");
    let bad_session = ClaudeSession::from_state(bad_state);
    bad_session
        .send_turn(TurnInput::text("ping"))
        .await
        .expect("send_turn");
    match recv_event(&mut bad_rx).await {
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(err),
            ..
        } => assert_eq!(err.code, ErrorCode::ProviderUnavailable),
        other => panic!("期望 ProviderUnavailable，实际 {other:?}"),
    }
}

#[tokio::test]
async fn handshake_error_slot_preserves_pre_init_result_and_malformed_question_never_auto_allows() {
    // 1) `--resume` 进程先发错误 result 再断链，即使 send_control 晚于泵退出才执行也能读到错误槽。
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, Some("sid-old"));
    let (ch, inbound, mut peer) = duplex_ndjson(4096);
    let slot = new_handshake_error_slot();
    let (_activate_tx, activate_rx) = oneshot::channel();
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        inbound,
        activate_rx,
        Arc::clone(&slot),
        None,
    ));
    peer.send(&json!({
        "type": "result",
        "is_error": true,
        "result": "No conversation found with session ID: sid-old"
    }))
    .await;
    peer.shutdown_write().await;
    wait_pump(pump).await;
    let err = state
        .send_control_with_slot(&ch, json!({ "subtype": "initialize" }), Some(&slot))
        .await
        .expect_err("应返回握手前 result 错误");
    assert!(resume_session_missing(&err), "应保留会话缺失标记: {err}");

    // 2) Auto 模式下畸形 AskUserQuestion 绝不得降级自动放行，必须明确返回 deny。
    let (q_state, mut q_events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (q_ch, _q_in, mut q_peer) = duplex_ndjson(4096);
    q_state.channel.set(Arc::clone(&q_ch)).await;
    let tg = q_state.flags.try_begin_turn().expect("begin");
    q_state
        .channel
        .bind_turn(&q_ch, &q_state.flags, tg)
        .await
        .expect("bind");
    *q_state.sent_turn.lock().await = tg;
    handle_inbound_message(
        &q_state,
        &q_ch,
        &json!({
            "type": "control_request",
            "request_id": "bad-q",
            "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": {} }
        }),
    )
    .await;
    let reply = q_peer.recv().await;
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
    assert!(q_events.try_recv().is_err());

    // 3) 写失败（BrokenPipe）早于泵读完握手前 result 时，send_control_with_slot 必须等待槽离开 Pending 再返回准确错误。
    let (r_state, _r_events) = ClaudeState::for_test(PermissionMode::Auto, Some("sid-race"));
    let (r_ch, _r_in, _r_peer) = duplex_ndjson(4096);
    let r_slot = new_handshake_error_slot();
    r_ch.shutdown().await;
    let send_task = tokio::spawn({
        let st = Arc::clone(&r_state);
        let ch = Arc::clone(&r_ch);
        let slot = Arc::clone(&r_slot);
        async move {
            st.send_control_with_slot(&ch, json!({ "subtype": "initialize" }), Some(&slot))
                .await
        }
    });
    tokio::task::yield_now().await;
    // 模拟入站泵晚一步收到握手前错误 result 并落槽唤醒等待者。
    r_slot.set_error("Claude 续聊结果错误: No conversation found with session ID: sid-race".into());
    let raced_err = tokio::time::timeout(Duration::from_secs(1), send_task)
        .await
        .expect("应被 watch 立即唤醒")
        .expect("join")
        .expect_err("应返回握手前 result 错误");
    assert!(resume_session_missing(&raced_err), "got: {raced_err}");
}
