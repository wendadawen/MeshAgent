use std::time::Duration;

use mesh_protocol::ErrorCode;
use serde_json::json;

use super::*;
use crate::claude::session::ClaudeSession;
use crate::test_support::{assert_drained_count, duplex_ndjson, recv_event};
use crate::traits::DriverSession;

impl ClaudeState {
    pub(in crate::claude) fn for_test(
        permission: PermissionMode,
        external_id: Option<&str>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let (stopped_tx, _) = watch::channel(false);
        let ext = external_id.map(str::to_owned);
        let state = Arc::new(Self {
            bin: PathBuf::from("claude"),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            cache_ttl: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(ext.clone()),
            model_state: Mutex::new(ClaudeModelState {
                model: "sonnet".into(),
                applied_model: Some("sonnet".into()),
                applied_fast: Some(false),
                ..Default::default()
            }),
            permission: Mutex::new(permission),
            channel: ConnSlot::default(),
            active_channel: std::sync::Mutex::new(None),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            in_flight_control_ids: std::sync::Mutex::new(HashSet::new()),
            control_waiters: std::sync::Mutex::new(HashMap::new()),
            parser: Mutex::new(ClaudeTurnParser::new(ext)),
            quota_cache: Arc::new(ClaudeQuotaCache::default()),
            init_cache: Arc::new(ClaudeInitCache::default()),
            flags: TurnFlags::default(),
            steers: Default::default(),
            steer_gate: Mutex::new(()),
            sent_turn: Mutex::new(0),
            sent_turn_notify: Notify::new(),
            background_tasks: Default::default(),
            stopped_tx,
            cancel_grace_ms: AtomicU64::new(5_000),
        });
        (state, rx)
    }

    pub(in crate::claude) async fn wait_sent_turn_nonzero(&self) {
        loop {
            let notified = self.sent_turn_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if *self.sent_turn.lock().await != 0 {
                return;
            }
            notified.await;
        }
    }
}

fn activated_rx() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(());
    rx
}

pub(in crate::claude) fn spawn_activated_pump(
    state: &Arc<ClaudeState>,
    ch: &Arc<NdjsonChannel>,
    inbound: crate::stdio::ndjson::BoundedRx<Value>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(pump_claude(
        Arc::clone(state),
        Arc::clone(ch),
        inbound,
        activated_rx(),
        new_handshake_error_slot(),
        None,
    ))
}

pub(in crate::claude) fn spawn_gated_pump(
    state: &Arc<ClaudeState>,
    ch: &Arc<NdjsonChannel>,
    inbound: crate::stdio::ndjson::BoundedRx<Value>,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let (activate, activated) = oneshot::channel();
    let pump = tokio::spawn(pump_claude(
        Arc::clone(state),
        Arc::clone(ch),
        inbound,
        activated,
        new_handshake_error_slot(),
        None,
    ));
    (activate, pump)
}

pub(in crate::claude) async fn wait_pump(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("等待泵退出超时")
        .expect("泵异常");
}

#[test]
fn routes_tool_permissions_to_stdio_without_deprecated_bypass_flag() {
    let args = build_claude_args_with_options(&ClaudeLaunchArgs {
        model: "sonnet",
        system_prompt: Some("mesh rule"),
        ..Default::default()
    })
    .expect("合法启动参数应构造成功");
    assert!(args.iter().any(|arg| arg == "--permission-prompts=host"));
    assert!(
        args.iter()
            .any(|arg| arg == "--permission-prompt-tool=stdio")
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--permission-mode", "default"])
    );
    assert!(
        !args
            .iter()
            .any(|arg| arg == "--allow-dangerously-skip-permissions")
    );
    assert!(
        args.iter()
            .any(|arg| arg == "--append-system-prompt=mesh rule")
    );
    let plain = build_claude_args_with_options(&ClaudeLaunchArgs {
        model: "sonnet",
        system_prompt: Some("  "),
        ..Default::default()
    })
    .expect("空白 system_prompt 应构造成功");
    assert!(
        !plain
            .iter()
            .any(|arg| arg.starts_with("--append-system-prompt"))
    );
}

#[tokio::test]
async fn set_model_with_effort_change_during_active_turn_skips_control_frame() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    state.flags.set_active_for_test(true);

    let (ch, _rx, mut peer) = duplex_ndjson(4096);
    state.channel.set(Arc::clone(&ch)).await;

    let session = ClaudeSession::from_state(Arc::clone(&state));
    // 运行中变更 effort：不得阻塞等待向即将重建的旧进程发 `set_model` 控制帧。
    session
        .set_model("opus", Some("max"), false, false, Some("1m"))
        .await
        .expect("set_model should succeed without control roundtrip");
    let m = state.model_state.lock().await;
    assert_eq!(m.model, "opus");
    assert_eq!(m.effort.as_deref(), Some("max"));
    assert_eq!(m.context_tier.as_deref(), Some("1m"));
    drop(m);

    ch.shutdown().await;
    peer.shutdown_write().await;
    assert!(
        peer.recv_line().await.is_none(),
        "运行中切 effort 不得向旧进程发送多余 set_model 控制帧"
    );
}

async fn bind_test_turn(state: &ClaudeState, ch: &Arc<NdjsonChannel>) {
    state.channel.set(Arc::clone(ch)).await;
    let tg = state.flags.try_begin_turn().expect("begin");
    state
        .channel
        .bind_turn(ch, &state.flags, tg)
        .await
        .expect("bind");
    *state.sent_turn.lock().await = tg;
}

#[tokio::test]
async fn stale_channel_frames_cannot_corrupt_or_finish_active_turn() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, Some("sid-cur"));
    let (old_ch, old_rx, mut old_peer) = duplex_ndjson(8192);
    let (new_ch, new_rx, mut new_peer) = duplex_ndjson(8192);
    bind_test_turn(&state, &new_ch).await;

    let old_pump = spawn_activated_pump(&state, &old_ch, old_rx);
    let new_pump = spawn_activated_pump(&state, &new_ch, new_rx);

    // 旧通道陆续发来审批请求、init、正文和 result，均不得干扰当前轮次。
    old_peer
        .send(&json!({
            "type": "control_request",
            "request_id": "stale-req",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "rm -rf /tmp/x" } }
        }))
        .await;
    let stale_reply = old_peer.recv().await;
    assert_eq!(
        stale_reply["response"]["response"]["behavior"], "deny",
        "旧通道即使在 Auto 模式也不得自动放行工具"
    );

    old_peer
        .send(&json!({ "type": "system", "subtype": "init", "session_id": "sid-stale" }))
        .await;
    old_peer
        .send(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "旧通道串流" } }
        }))
        .await;
    old_peer
        .send(&json!({ "type": "result", "is_error": false, "result": "旧通道结果" }))
        .await;
    old_peer.shutdown_write().await;
    drop(old_peer);
    wait_pump(old_pump).await;

    assert!(
        state.flags.is_active(),
        "旧通道的 result 不得提前结束当前新通道轮次"
    );
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-cur"));

    // 随后当前新通道正常输出并收尾。
    new_peer
        .send(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "新通道正文" } }
        }))
        .await;
    new_peer
        .send(&json!({ "type": "result", "is_error": false, "result": "新通道正文" }))
        .await;
    new_peer.shutdown_write().await;
    drop(new_peer);
    wait_pump(new_pump).await;

    let mut collected = Vec::new();
    while let Ok(ev) = events.try_recv() {
        collected.push(ev);
    }
    assert!(
        !collected
            .iter()
            .any(|e| matches!(e, DriverEvent::TextDelta { text } if text.contains("旧通道"))),
        "旧通道正文不得进入事件流: {collected:?}"
    );
    assert!(
        !collected.iter().any(
            |e| matches!(e, DriverEvent::ExternalId { external_id } if external_id == "sid-stale")
        ),
        "旧通道 session_id 不得覆盖当前会话"
    );
    assert_eq!(
        collected
            .iter()
            .filter(|e| matches!(e, DriverEvent::TurnFinished { .. }))
            .count(),
        1
    );
    assert!(collected.iter().any(|e| matches!(
        e,
        DriverEvent::TextDelta { text } if text == "新通道正文"
    )));
    assert!(collected.iter().any(|e| matches!(
        e,
        DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            ..
        }
    )));
}

#[tokio::test]
async fn cancelled_and_idle_turns_deny_control_requests_and_suppress_late_output() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, None);
    let (ch, rx, mut peer) = duplex_ndjson(8192);
    bind_test_turn(&state, &ch).await;
    state.flags.mark_cancelled();

    let pump = spawn_activated_pump(&state, &ch, rx);

    peer.send(&json!({
        "type": "control_request",
        "request_id": "late-auto",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "echo hi" } }
    }))
    .await;
    let reply = peer.recv().await;
    assert_eq!(
        reply["response"]["response"]["behavior"], "deny",
        "打断后 Auto 模式不得自动放行工具"
    );
    assert_eq!(reply["response"]["response"]["interrupt"], true);

    peer.send(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "打断后迟到正文" } }
    }))
    .await;
    peer.send(&json!({ "type": "result", "is_error": false, "result": "打断后回退正文" }))
        .await;

    // 2. 轮次已结束进入空闲态：孤立 control_request 与 stream_event 均不得放行或产生幽灵卡。
    // 先等 TurnFinished 确认已回到空闲态。
    let mut first_turn = Vec::new();
    loop {
        let ev = recv_event(&mut events).await;
        let done = matches!(ev, DriverEvent::TurnFinished { .. });
        first_turn.push(ev);
        if done {
            break;
        }
    }
    assert!(
        !first_turn.iter().any(|e| matches!(
            e,
            DriverEvent::TextDelta { .. } | DriverEvent::ApprovalRequested { .. }
        )),
        "打断后不得输出正文或审批卡: {first_turn:?}"
    );
    assert!(matches!(
        first_turn.last(),
        Some(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        })
    ));

    // 切到 Ask 模式模拟空闲时到达的孤立审批与提问，必须直接拒绝且不入队。
    *state.permission.lock().await = PermissionMode::Ask;
    peer.send(&json!({
        "type": "control_request",
        "request_id": "idle-ask",
        "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
    }))
    .await;
    let idle_reply = peer.recv().await;
    assert_eq!(idle_reply["response"]["response"]["behavior"], "deny");

    peer.send(&json!({
        "type": "control_request",
        "request_id": "idle-q",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "AskUserQuestion",
            "input": { "questions": [{ "question": "继续？", "options": [{ "label": "是" }] }] }
        }
    }))
    .await;
    let idle_q_reply = peer.recv().await;
    assert_eq!(idle_q_reply["response"]["response"]["behavior"], "deny");

    peer.send(&json!({
        "type": "stream_event",
        "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "空闲杂音" } }
    }))
    .await;
    peer.shutdown_write().await;
    drop(peer);
    wait_pump(pump).await;

    assert!(state.approvals.is_empty().await);
    assert!(state.questions.is_empty().await);
    while let Ok(ev) = events.try_recv() {
        assert!(
            !matches!(
                ev,
                DriverEvent::ApprovalRequested { .. }
                    | DriverEvent::QuestionRequested { .. }
                    | DriverEvent::TextDelta { .. }
            ),
            "空闲期不得产生审批、提问或正文事件: {ev:?}"
        );
    }
}

#[tokio::test]
async fn control_response_only_resolves_waiter_of_same_channel() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);

    let (old_ch, old_rx, mut old_peer) = duplex_ndjson(4096);
    let (new_ch, new_rx, mut new_peer) = duplex_ndjson(4096);

    let (tx, mut rx) = oneshot::channel();
    state
        .control_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("req-1".into(), (Arc::as_ptr(&new_ch) as usize, tx));

    let old_pump = spawn_activated_pump(&state, &old_ch, old_rx);
    old_peer
        .send(&json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": "req-1", "error": "spoofed" }
        }))
        .await;
    old_peer.shutdown_write().await;
    drop(old_peer);
    wait_pump(old_pump).await;

    assert!(
        rx.try_recv().is_err(),
        "旧通道的 control_response 不得解开新通道的等待者"
    );

    let new_pump = spawn_activated_pump(&state, &new_ch, new_rx);
    new_peer
        .send(&json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": "req-1" }
        }))
        .await;
    let resolved = tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("等待新通道回包超时")
        .expect("等待者被提前丢弃")
        .expect("预期成功回包");
    assert_eq!(resolved["subtype"], "success");
    new_peer.shutdown_write().await;
    drop(new_peer);
    wait_pump(new_pump).await;
}

#[tokio::test]
async fn handshake_failure_stays_isolated_and_reset_precedes_new_external_id() {
    let (state, mut events) = ClaudeState::for_test(PermissionMode::Auto, Some("sid-old"));
    state.flags.set_active_for_test(true);

    // 1. 失败的 --resume 通道在未激活前发出 init 与错误 result，不得清空 external_id 或提前结束轮次。
    let (bad_ch, bad_rx, mut bad_peer) = duplex_ndjson(4096);
    let (bad_act_tx, bad_pump) = spawn_gated_pump(&state, &bad_ch, bad_rx);

    bad_peer
        .send(&json!({ "type": "system", "subtype": "init", "session_id": "sid-bad" }))
        .await;
    bad_peer
        .send(&json!({ "type": "result", "is_error": true, "result": "No conversation found" }))
        .await;
    drop(bad_act_tx);
    bad_peer.shutdown_write().await;
    drop(bad_peer);
    wait_pump(bad_pump).await;

    assert!(state.flags.is_active());
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-old"));
    assert!(events.try_recv().is_err(), "未激活失败通道不得发出任何事件");

    // 2. 回退新建通道握手期间提前到达 system/init，安装后必须先发 SessionReset 再发新 ExternalId。
    let (ok_ch, ok_rx, mut ok_peer) = duplex_ndjson(4096);
    let (ok_act_tx, ok_pump) = spawn_gated_pump(&state, &ok_ch, ok_rx);

    ok_peer
        .send(&json!({ "type": "system", "subtype": "init", "session_id": "sid-fresh" }))
        .await;
    state
        .install_channel(LaunchedChannel {
            channel: Arc::clone(&ok_ch),
            activate_tx: ok_act_tx,
            model: "sonnet".into(),
            target: ModelTarget {
                model: "sonnet".into(),
                context_tier: None,
                effort: None,
                fast: false,
                thinking: false,
            },
            reset_reason: Some("回退新建".into()),
        })
        .await
        .expect("安装新通道应成功");

    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(recv_event(&mut events).await);
    }
    let reset_pos = seen
        .iter()
        .position(|e| matches!(e, DriverEvent::SessionReset { .. }))
        .expect("应发出 SessionReset");
    let ext_pos = seen
        .iter()
        .position(
            |e| matches!(e, DriverEvent::ExternalId { external_id } if external_id == "sid-fresh"),
        )
        .expect("应发出新 ExternalId");
    assert!(
        reset_pos < ext_pos,
        "SessionReset 必须在新的 ExternalId 之前: {seen:?}"
    );
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-fresh"));

    ok_peer.shutdown_write().await;
    drop(ok_peer);
    wait_pump(ok_pump).await;
}

#[tokio::test]
async fn set_model_during_active_turn_does_not_wait_for_ready_gate() {
    let (state, _events) = ClaudeState::for_test(PermissionMode::Auto, None);
    state.flags.set_active_for_test(true);
    // 模拟冷启动初始化正持有 ready_gate：活跃轮中切模型必须立即更新目标并返回，不得阻塞。
    let _ready_hold = state.ready_gate.lock().await;
    let session = ClaudeSession::from_state(Arc::clone(&state));
    tokio::time::timeout(
        Duration::from_millis(200),
        session.set_model("opus", Some("high"), true, true, Some("1m")),
    )
    .await
    .expect("活跃轮切模型不得阻塞于 ready_gate")
    .expect("set_model 成功");
    let m = state.model_state.lock().await;
    assert_eq!(m.model, "opus");
    assert_eq!(m.effort.as_deref(), Some("high"));
    assert!(m.fast);
    assert!(m.thinking);
    assert_eq!(m.context_tier.as_deref(), Some("1m"));
}

#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;
#[cfg(unix)]
#[path = "resume_tests.rs"]
mod resume_tests;
