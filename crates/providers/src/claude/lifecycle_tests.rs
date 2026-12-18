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
async fn warmup_reconciles_wire_model_before_activation() {
    let (state, _events) = test_state(PermissionMode::Auto, None);
    let (ch, inbound, sr, mut sw) = duplex_channel(8192);
    let (activate, activated) = oneshot::channel();
    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        inbound,
        activated,
        None,
    ));
    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .set_model("opus", None, false, false, Some("1m"))
        .await
        .expect("预热期间切模型");
    let mut lines = BufReader::new(sr).lines();
    let install = state.install_channel(LaunchedChannel {
        channel: Arc::clone(&ch),
        activate_tx: activate,
        model: "sonnet".into(),
        effort: None,
        fast: false,
        thinking: false,
        reset_reason: None,
    });
    let peer = async {
        let frame = read_frame(&mut lines).await;
        assert_eq!(frame["request"]["subtype"], "set_model");
        assert_eq!(frame["request"]["model"], "opus[1m]");
        assert!(state.channel.get().await.is_none());
        write_frame(&mut sw, &json!({"type":"control_response", "response":{"subtype":"success","request_id":frame["request_id"]}})).await;
    };
    let (result, ()) = tokio::join!(install, peer);
    assert!(result.expect("安装").is_some());
    assert_eq!(state.model_state.lock().await.applied_model, "opus[1m]");
    assert!(state.channel.is_current(&ch).await);
    ch.shutdown().await;
    wait_pump(pump).await;
}

#[tokio::test]
async fn changed_warmup_effort_discards_unactivated_process_for_restart() {
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    let (ch, _inbound, _sr, _sw) = duplex_channel(1024);
    let (activate, activated) = oneshot::channel();
    let session = ClaudeSession::from_state(Arc::clone(&state));
    session
        .set_model("opus", Some("max"), false, false, None)
        .await
        .expect("切换强度");
    let installed = state
        .install_channel(LaunchedChannel {
            channel: Arc::clone(&ch),
            activate_tx: activate,
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            reset_reason: None,
        })
        .await
        .expect("重启");
    assert!(installed.is_none());
    assert!(activated.await.is_err());
    assert!(ch.is_closed());
    assert!(state.channel.get().await.is_none());
    assert!(events.try_recv().is_err());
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
