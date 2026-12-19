use super::*;
use crate::traits::TurnInput;

#[tokio::test]
async fn duplicate_results_cannot_end_next_turn_before_or_after_send() {
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    let (ch, _inbound, sr, _sw) = duplex_channel(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let mut lines = BufReader::new(sr).lines();
    session
        .send_turn(TurnInput::text("甲"))
        .await
        .expect("甲轮");
    assert_eq!(read_frame(&mut lines).await["type"], "user");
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
    assert_eq!(read_frame(&mut lines).await["type"], "user");
    handle_inbound_message(&state, &ch, &old).await;
    state.finish_turn(first, false, true, None, None).await;
    assert!(state.flags.running(second));
    assert!(events.try_recv().is_err());
    handle_inbound_message(&state, &ch, &json!({"type":"result", "request_id":"b"})).await;
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::TurnFinished { ok: true, .. })
    ));
    assert!(!state.flags.is_active());
}

#[tokio::test]
async fn obsolete_background_task_does_not_write_user_input() {
    let (state, _events) = test_state(PermissionMode::Auto, None);
    let (ch, _inbound, sr, _sw) = duplex_channel(8192);
    state.channel.set(Arc::clone(&ch)).await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let mut lines = BufReader::new(sr).lines();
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
    let frame = read_frame(&mut lines).await;
    assert!(frame.to_string().contains("有效输入"));
    assert_eq!(Some(*state.sent_turn.lock().await), state.flags.current());
}

#[tokio::test]
async fn install_channel_records_applied_state_and_activates_pump() {
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    let (ch, inbound, _sr, _sw) = duplex_channel(1024);
    let (activate, activated) = oneshot::channel();
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        inbound,
        activated,
        None,
    ));
    let installed = state
        .install_channel(LaunchedChannel {
            channel: Arc::clone(&ch),
            activate_tx: activate,
            model: "opus[1m]".into(),
            effort: Some("high".into()),
            fast: true,
            thinking: true,
            reset_reason: None,
        })
        .await
        .expect("安装");
    assert!(Arc::ptr_eq(&installed, &ch));
    assert!(state.channel.is_current(&ch).await);
    {
        let m = state.model_state.lock().await;
        assert_eq!(m.applied_model, "opus[1m]");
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
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    let (ch, inbound, sr, mut sw) = duplex_channel(8192);
    let (activate, activated) = oneshot::channel();
    activate.send(()).expect("激活");
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        inbound,
        activated,
        None,
    ));
    state.channel.set(Arc::clone(&ch)).await;
    state.model_state.lock().await.applied_model = "sonnet".into();
    let session = ClaudeSession::from_state(Arc::clone(&state));
    let mut lines = BufReader::new(sr).lines();

    session
        .send_turn(TurnInput::text("甲轮"))
        .await
        .expect("发起甲轮");
    assert_eq!(read_frame(&mut lines).await["type"], "user");

    // 活跃轮中仅更新内存目标，绝不发同步 set_model 控制帧阻塞当前轮。
    session
        .set_model("opus", None, false, false, Some("1m"))
        .await
        .expect("活跃轮切模型应直接返回");
    {
        let m = state.model_state.lock().await;
        assert_eq!(m.model, "opus");
        assert_eq!(m.context_tier.as_deref(), Some("1m"));
        assert_eq!(m.applied_model, "sonnet");
    }

    write_frame(&mut sw, &json!({ "type": "result", "uuid": "r1" })).await;
    let finished = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("等待甲轮结束")
        .expect("事件通道");
    assert!(matches!(
        finished,
        DriverEvent::TurnFinished { ok: true, .. }
    ));

    // 下一轮 ensure_channel 必须先下发 set_model，再发送新用户输入。
    session
        .send_turn(TurnInput::text("乙轮"))
        .await
        .expect("发起乙轮");
    let ctrl = read_frame(&mut lines).await;
    assert_eq!(ctrl["type"], "control_request");
    assert_eq!(ctrl["request"]["subtype"], "set_model");
    assert_eq!(ctrl["request"]["model"], "opus[1m]");
    write_frame(
        &mut sw,
        &json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": ctrl["request_id"] }
        }),
    )
    .await;
    let user = read_frame(&mut lines).await;
    assert_eq!(user["type"], "user");
    assert!(user.to_string().contains("乙轮"));
    assert_eq!(state.model_state.lock().await.applied_model, "opus[1m]");

    ch.shutdown().await;
    wait_pump(pump).await;
}

#[tokio::test]
async fn cancelled_initializer_closes_unactivated_channel() {
    let (state, _events) = test_state(PermissionMode::Auto, None);
    let (channel, inbound, _reader, _writer) = duplex_channel(1024);
    let (activate, ready) = oneshot::channel();
    let pump = tokio::spawn(pump_claude(
        state,
        Arc::clone(&channel),
        inbound,
        ready,
        None,
    ));
    drop(activate);
    wait_pump(pump).await;
    assert!(channel.is_closed());
}

#[tokio::test]
async fn failed_initialize_write_reports_missing_resume_from_stderr() {
    let (state, _events) = test_state(PermissionMode::Auto, Some("old"));
    let (channel, _inbound, _reader, _writer) = duplex_channel(1024);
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
    let (state, mut events) = test_state(PermissionMode::Ask, None);
    let (old_ch, old_inbound, _old_r, _old_w) = duplex_channel(1024);
    let (new_ch, _new_inbound, _new_r, _new_w) = duplex_channel(1024);

    // 安装旧通道后模拟新轮 T2 绑定到新代号 99，且分别在旧/新通道挂起审批与提问。
    state.channel.set(Arc::clone(&old_ch)).await;
    let t2 = state.flags.try_begin_turn().expect("begin T2");
    assert!(state.flags.bind_conn(t2, 99));

    let _old_a = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                channel: Arc::clone(&old_ch),
                request_id: "old-a".into(),
                input: json!({}),
            },
        )
        .await;
    let _new_a = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                channel: Arc::clone(&new_ch),
                request_id: "new-a".into(),
                input: json!({}),
            },
        )
        .await;
    let _old_q = state
        .questions
        .insert_if(
            || true,
            PendingQuestion {
                channel: Arc::clone(&old_ch),
                request_id: "old-q".into(),
                question_keys: vec!["k".into()],
                input: json!({}),
            },
        )
        .await;
    let _new_q = state
        .questions
        .insert_if(
            || true,
            PendingQuestion {
                channel: Arc::clone(&new_ch),
                request_id: "new-q".into(),
                question_keys: vec!["k".into()],
                input: json!({}),
            },
        )
        .await;

    let (activate, activated) = oneshot::channel();
    activate.send(()).expect("激活");
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&old_ch),
        old_inbound,
        activated,
        None,
    ));
    old_ch.shutdown().await;
    wait_pump(pump).await;

    assert!(state.flags.running(t2), "旧通道退出绝不能斩杀新轮 T2");
    assert_eq!(
        state
            .approvals
            .drain_if(|item| Arc::ptr_eq(&item.channel, &new_ch))
            .await
            .len(),
        1,
        "新通道审批不得被旧通道退出误撤"
    );
    assert_eq!(
        state
            .questions
            .drain_if(|q| Arc::ptr_eq(&q.channel, &new_ch))
            .await
            .len(),
        1,
        "新通道提问不得被旧通道退出误撤"
    );
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, DriverEvent::TurnFinished { .. }));
    }
}

#[tokio::test]
async fn stale_channel_result_cannot_finish_new_turn_on_replaced_channel() {
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    let (old_ch, _old_in, _old_r, _old_w) = duplex_channel(1024);
    let (new_ch, _new_in, _new_r, _new_w) = duplex_channel(1024);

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
    let (state, _events) = test_state(PermissionMode::Auto, None);
    // 使用极小双工缓冲让 user 帧写入阶段可与 interrupt 并发交错。
    let (ch, inbound, server_r, _server_w) = duplex_channel(16);
    state.channel.set(Arc::clone(&ch)).await;
    {
        let mut m = state.model_state.lock().await;
        m.applied_thinking = Some(false);
    }
    let (activate, ready) = oneshot::channel();
    activate.send(()).expect("激活");
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        inbound,
        ready,
        None,
    ));

    let session = ClaudeSession::from_state(Arc::clone(&state));
    // 发送超大 user 帧触发阻塞写入，趁 `sent_turn` 已发布、写入未完成时打断，验证写完后补发 interrupt 帧。
    let big_text = "x".repeat(256);
    session
        .send_turn(TurnInput::text(big_text))
        .await
        .expect("send_turn");
    // 等待 sent_turn 发布（事件驱动轮询让步，无固定 sleep）。
    tokio::time::timeout(Duration::from_secs(2), async {
        while *state.sent_turn.lock().await == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待 sent_turn 发布");

    // 模拟 interrupt() 抢先标记取消（且已在 user 帧之前发过空打断），此时仅靠 send_turn 写完后补发 interrupt。
    let sent_gen = *state.sent_turn.lock().await;
    assert_eq!(state.flags.mark_cancelled(), Some(sent_gen));

    let mut lines = BufReader::new(server_r).lines();
    let first = read_frame(&mut lines).await;
    assert_eq!(first["type"], "user");
    let second = read_frame(&mut lines).await;
    assert_eq!(second["type"], "control_request");
    assert_eq!(second["request"]["subtype"], "interrupt");

    ch.shutdown().await;
    wait_pump(pump).await;
}

#[test]
fn distinguishes_api_connection_loss_from_other_turn_errors() {
    assert_eq!(
        result_error("API Error: Stream error: unexpected EOF during chunk size line".into()).code,
        ErrorCode::AgentConnection
    );
    assert_eq!(
        result_error("API Error: authentication failed".into()).code,
        ErrorCode::TurnFailed
    );
}

#[tokio::test]
async fn control_request_rejects_mismatched_conn_or_sent_turn_and_allows_current() {
    let (state, mut events) = test_state(PermissionMode::Ask, None);
    let (old_ch, _old_in, old_sr, _old_sw) = duplex_channel(4096);
    let (new_ch, _new_in, new_sr, _new_sw) = duplex_channel(4096);
    let mut old_lines = BufReader::new(old_sr).lines();
    let mut new_lines = BufReader::new(new_sr).lines();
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
    let reply = read_frame(&mut new_lines).await;
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
    assert!(state.approvals.is_empty().await);
    assert!(events.try_recv().is_err());

    // 2. 非当前槽位连接：必须拒绝且不得弹出审批。
    *state.sent_turn.lock().await = t1;
    handle_inbound_message(&state, &old_ch, &approval_req).await;
    let old_reply = read_frame(&mut old_lines).await;
    assert_eq!(old_reply["response"]["response"]["behavior"], "deny");
    assert!(state.approvals.is_empty().await);

    // 3. 槽位代号被更新且未重绑（conn_gen != owner_conn_gen）：必须拒绝。
    state.channel.set(Arc::clone(&old_ch)).await;
    handle_inbound_message(&state, &old_ch, &approval_req).await;
    let mismatch_reply = read_frame(&mut old_lines).await;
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
