use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, PermissionMode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::*;
use crate::claude::map::ClaudeTurnParser;
use crate::claude::quota::ClaudeQuotaCache;
use crate::claude::session::ClaudeSession;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession};

fn test_state(
    permission: PermissionMode,
    external_id: Option<&str>,
) -> (Arc<ClaudeState>, mpsc::UnboundedReceiver<DriverEvent>) {
    let (events, rx) = mpsc::unbounded_channel();
    let ext = external_id.map(str::to_owned);
    let state = Arc::new(ClaudeState {
        bin: PathBuf::from("claude"),
        cwd: std::env::temp_dir(),
        env: Vec::new(),
        mcp_servers: Vec::new(),
        auto_compact_tokens: None,
        system_prompt: None,
        events,
        external_id: Mutex::new(ext.clone()),
        model_state: Mutex::new(ClaudeModelState {
            model: "sonnet".into(),
            applied_model: "sonnet".into(),
            applied_fast: Some(false),
            ..Default::default()
        }),
        permission: Mutex::new(permission),
        channel: ConnSlot::default(),
        ready_gate: Mutex::new(()),
        approvals: PendingMap::default(),
        questions: PendingMap::default(),
        control_waiters: std::sync::Mutex::new(HashMap::new()),
        parser: Mutex::new(ClaudeTurnParser::new(ext)),
        quota_cache: Arc::new(ClaudeQuotaCache::default()),
        init_cache: Arc::new(ClaudeInitCache::default()),
        flags: TurnFlags::default(),
        sent_turn: Mutex::new(0),
    });
    (state, rx)
}

async fn write_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, value: &Value) {
    let line = format!("{}\n", serde_json::to_string(value).expect("序列化测试帧"));
    writer.write_all(line.as_bytes()).await.expect("写入测试帧");
    writer.flush().await.expect("刷新测试帧");
}

async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .expect("读取控制回包超时")
        .expect("读取控制回包失败")
        .expect("控制回包通道提前关闭");
    serde_json::from_str(&line).expect("解析控制回包 JSON")
}

fn activated_rx() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(());
    rx
}

async fn wait_pump(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("等待泵退出超时")
        .expect("泵异常");
}

fn duplex_channel(
    buf: usize,
) -> (
    Arc<NdjsonChannel>,
    mpsc::Receiver<Value>,
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let (client, server) = tokio::io::duplex(buf);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let (ch, rx) = NdjsonChannel::from_streams(cw, cr);
    (Arc::new(ch), rx, sr, sw)
}

#[test]
fn routes_tool_permissions_to_stdio_without_deprecated_bypass_flag() {
    let args = build_claude_args(None, "sonnet", None, None, None, Some("mesh rule"));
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
        args.windows(2)
            .any(|pair| pair == ["--append-system-prompt", "mesh rule"])
    );
    let plain = build_claude_args(None, "sonnet", None, None, None, Some("  "));
    assert!(!plain.iter().any(|arg| arg == "--append-system-prompt"));
}

#[tokio::test]
async fn set_model_with_effort_change_during_active_turn_skips_control_frame() {
    let (state, _events) = test_state(PermissionMode::Auto, None);
    state.flags.set_active_for_test(true);

    let (ch, _rx, sr, sw) = duplex_channel(4096);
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
    drop(sw);
    let mut lines = BufReader::new(sr).lines();
    assert!(
        lines.next_line().await.expect("read").is_none(),
        "运行中切 effort 不得向旧进程发送多余 set_model 控制帧"
    );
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
async fn stale_channel_frames_cannot_corrupt_or_finish_active_turn() {
    let (state, mut events) = test_state(PermissionMode::Auto, Some("sid-cur"));
    state.flags.set_active_for_test(true);

    let (old_ch, old_rx, old_sr, mut old_sw) = duplex_channel(8192);
    let (new_ch, new_rx, new_sr, mut new_sw) = duplex_channel(8192);
    drop(new_sr);

    // 仅 new_ch 为当前活跃通道，old_ch 代表已替换的旧进程残余流。
    state.channel.set(Arc::clone(&new_ch)).await;

    let old_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&old_ch),
        old_rx,
        activated_rx(),
        None,
    ));
    let new_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&new_ch),
        new_rx,
        activated_rx(),
        None,
    ));

    // 旧通道陆续发来审批请求、init、正文和 result，均不得干扰当前轮次。
    write_frame(
        &mut old_sw,
        &json!({
            "type": "control_request",
            "request_id": "stale-req",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "rm -rf /tmp/x" } }
        }),
    )
    .await;
    let mut old_lines = BufReader::new(old_sr).lines();
    let stale_reply = read_frame(&mut old_lines).await;
    assert_eq!(
        stale_reply["response"]["response"]["behavior"], "deny",
        "旧通道即使在 Auto 模式也不得自动放行工具"
    );

    write_frame(
        &mut old_sw,
        &json!({ "type": "system", "subtype": "init", "session_id": "sid-stale" }),
    )
    .await;
    write_frame(
        &mut old_sw,
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "旧通道串流" } }
        }),
    )
    .await;
    write_frame(
        &mut old_sw,
        &json!({ "type": "result", "is_error": false, "result": "旧通道结果" }),
    )
    .await;
    old_sw.shutdown().await.expect("关闭旧通道写端");
    drop(old_sw);
    drop(old_lines);
    wait_pump(old_pump).await;

    assert!(
        state.flags.is_active(),
        "旧通道的 result 不得提前结束当前新通道轮次"
    );
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-cur"));

    // 随后当前新通道正常输出并收尾。
    write_frame(
        &mut new_sw,
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "新通道正文" } }
        }),
    )
    .await;
    write_frame(
        &mut new_sw,
        &json!({ "type": "result", "is_error": false, "result": "新通道正文" }),
    )
    .await;
    new_sw.shutdown().await.expect("关闭新通道写端");
    drop(new_sw);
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
    // 1. Auto 模式下已打断：迟到的 can_use_tool 必须被拒绝且不得放出迟到正文或回退正文。
    let (state, mut events) = test_state(PermissionMode::Auto, None);
    state.flags.set_active_for_test(true);
    state.flags.set_cancelled_for_test(true);

    let (ch, rx, sr, mut sw) = duplex_channel(8192);
    state.channel.set(Arc::clone(&ch)).await;

    let pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ch),
        rx,
        activated_rx(),
        None,
    ));
    let mut lines = BufReader::new(sr).lines();

    write_frame(
        &mut sw,
        &json!({
            "type": "control_request",
            "request_id": "late-auto",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "echo hi" } }
        }),
    )
    .await;
    let reply = read_frame(&mut lines).await;
    assert_eq!(
        reply["response"]["response"]["behavior"], "deny",
        "打断后 Auto 模式不得自动放行工具"
    );
    assert_eq!(reply["response"]["response"]["interrupt"], true);

    write_frame(
        &mut sw,
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "打断后迟到正文" } }
        }),
    )
    .await;
    write_frame(
        &mut sw,
        &json!({ "type": "result", "is_error": false, "result": "打断后回退正文" }),
    )
    .await;

    // 2. 轮次已结束进入空闲态：孤立 control_request 与 stream_event 均不得放行或产生幽灵卡。
    // 先等 TurnFinished 确认已回到空闲态。
    let mut first_turn = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("等待打断收尾超时")
            .expect("事件流提前关闭");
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
    write_frame(
        &mut sw,
        &json!({
            "type": "control_request",
            "request_id": "idle-ask",
            "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } }
        }),
    )
    .await;
    let idle_reply = read_frame(&mut lines).await;
    assert_eq!(idle_reply["response"]["response"]["behavior"], "deny");

    write_frame(
        &mut sw,
        &json!({
            "type": "control_request",
            "request_id": "idle-q",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "input": { "questions": [{ "question": "继续？", "options": [{ "label": "是" }] }] }
            }
        }),
    )
    .await;
    let idle_q_reply = read_frame(&mut lines).await;
    assert_eq!(idle_q_reply["response"]["response"]["behavior"], "deny");

    write_frame(
        &mut sw,
        &json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "delta": { "type": "text_delta", "text": "空闲杂音" } }
        }),
    )
    .await;
    sw.shutdown().await.expect("关闭测试写端");
    drop(sw);
    drop(lines);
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
    let (state, _events) = test_state(PermissionMode::Auto, None);

    let (old_ch, old_rx, old_sr, mut old_sw) = duplex_channel(4096);
    drop(old_sr);
    let (new_ch, new_rx, new_sr, mut new_sw) = duplex_channel(4096);
    drop(new_sr);

    let (tx, mut rx) = oneshot::channel();
    state
        .control_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("req-1".into(), (Arc::as_ptr(&new_ch) as usize, tx));

    let old_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&old_ch),
        old_rx,
        activated_rx(),
        None,
    ));
    write_frame(
        &mut old_sw,
        &json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": "req-1", "error": "spoofed" }
        }),
    )
    .await;
    old_sw.shutdown().await.expect("关闭旧通道写端");
    drop(old_sw);
    wait_pump(old_pump).await;

    assert!(
        rx.try_recv().is_err(),
        "旧通道的 control_response 不得解开新通道的等待者"
    );

    let new_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&new_ch),
        new_rx,
        activated_rx(),
        None,
    ));
    write_frame(
        &mut new_sw,
        &json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": "req-1" }
        }),
    )
    .await;
    let resolved = tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("等待新通道回包超时")
        .expect("等待者被提前丢弃")
        .expect("预期成功回包");
    assert_eq!(resolved["subtype"], "success");
    new_sw.shutdown().await.expect("关闭新通道写端");
    drop(new_sw);
    wait_pump(new_pump).await;
}

#[tokio::test]
async fn handshake_failure_stays_isolated_and_reset_precedes_new_external_id() {
    let (state, mut events) = test_state(PermissionMode::Auto, Some("sid-old"));
    state.flags.set_active_for_test(true);

    // 1. 失败的 --resume 通道在未激活前发出 init 与错误 result，不得清空 external_id 或提前结束轮次。
    let (bad_ch, bad_rx, bad_sr, mut bad_sw) = duplex_channel(4096);
    drop(bad_sr);
    let (bad_act_tx, bad_act_rx) = oneshot::channel();
    let bad_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&bad_ch),
        bad_rx,
        bad_act_rx,
        None,
    ));

    write_frame(
        &mut bad_sw,
        &json!({ "type": "system", "subtype": "init", "session_id": "sid-bad" }),
    )
    .await;
    write_frame(
        &mut bad_sw,
        &json!({ "type": "result", "is_error": true, "result": "No conversation found" }),
    )
    .await;
    drop(bad_act_tx);
    bad_sw.shutdown().await.expect("关闭失败通道写端");
    drop(bad_sw);
    wait_pump(bad_pump).await;

    assert!(state.flags.is_active());
    assert_eq!(state.external_id.lock().await.as_deref(), Some("sid-old"));
    assert!(events.try_recv().is_err(), "未激活失败通道不得发出任何事件");

    // 2. 回退新建通道握手期间提前到达 system/init，安装后必须先发 SessionReset 再发新 ExternalId。
    let (ok_ch, ok_rx, ok_sr, mut ok_sw) = duplex_channel(4096);
    drop(ok_sr);
    let (ok_act_tx, ok_act_rx) = oneshot::channel();
    let ok_pump = tokio::spawn(pump_claude(
        Arc::clone(&state),
        Arc::clone(&ok_ch),
        ok_rx,
        ok_act_rx,
        None,
    ));

    write_frame(
        &mut ok_sw,
        &json!({ "type": "system", "subtype": "init", "session_id": "sid-fresh" }),
    )
    .await;
    state
        .install_channel(LaunchedChannel {
            channel: Arc::clone(&ok_ch),
            activate_tx: ok_act_tx,
            model: "sonnet".into(),
            effort: None,
            fast: false,
            thinking: false,
            reset_reason: Some("回退新建".into()),
        })
        .await
        .expect("安装新通道应成功");

    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(
            tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .expect("等待安装事件超时")
                .expect("事件流关闭"),
        );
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

    ok_sw.shutdown().await.expect("关闭新通道写端");
    drop(ok_sw);
    wait_pump(ok_pump).await;
}

#[path = "lifecycle_tests.rs"]
mod lifecycle_tests;
#[cfg(unix)]
#[path = "resume_tests.rs"]
mod resume_tests;
