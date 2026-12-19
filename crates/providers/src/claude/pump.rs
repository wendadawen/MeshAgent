//! Claude Code 入站消息泵：分发控制响应、审批/提问回调、流式事件与退出收尾。

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::claude::conn::ClaudeState;
use crate::claude::control::{
    RESULT_ERROR_PREFIX, exit_reason, handle_control_request, reject_control_request,
    resolve_control_response, result_error_with_code,
};
use crate::claude::result_class::classify_result;
use crate::json_util::str_field;
use crate::process::{PrivateTempFile, redact_mcp_secrets};
use crate::session_kit::{ConnClosed, on_conn_closed};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

pub(super) async fn pump_claude(
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    mut rx: mpsc::Receiver<Value>,
    mut activate_rx: oneshot::Receiver<()>,
    _mcp_file: Option<PrivateTempFile>,
) {
    let mut activated = false;
    let mut pending_init: Option<Value> = None;
    loop {
        let next = if activated {
            rx.recv().await
        } else {
            tokio::select! {
                biased;
                res = &mut activate_rx => {
                    if res.is_ok() {
                        activated = true;
                        if let Some(init_msg) = pending_init.take()
                            && !handle_inbound_message(&state, &channel, &init_msg).await
                        {
                            break;
                        }
                        continue;
                    }
                    // 握手任务被取消，立即回收进程并释放临时 MCP 文件。
                    channel.shutdown().await;
                    break;
                }
                msg = rx.recv() => msg,
            }
        };
        let Some(msg) = next else {
            break;
        };
        if !activated {
            match str_field(&msg, "type") {
                Some("control_response") => resolve_control_response(&state, &channel, &msg).await,
                Some("system") if str_field(&msg, "subtype") == Some("init") => {
                    pending_init = Some(msg);
                }
                Some("result") => {
                    let cls = classify_result(&msg);
                    if cls.is_error {
                        let detail = redact_mcp_secrets(
                            cls.message.as_deref().unwrap_or("未知错误"),
                            &state.mcp_servers,
                        );
                        wake_control_waiters_with_reason(
                            &state,
                            &channel,
                            format!("{RESULT_ERROR_PREFIX}: {detail}"),
                        );
                        channel.shutdown().await;
                        break;
                    }
                }
                Some("control_request") => reject_control_request(&channel, &msg).await,
                _ => {}
            }
            continue;
        }
        if !handle_inbound_message(&state, &channel, &msg).await {
            break;
        }
    }

    let raw_stderr = channel.stderr_snapshot().await;
    wake_control_waiters(&state, &channel, &raw_stderr);
    let _owned = on_conn_closed(
        &state.channel,
        |cur| Arc::ptr_eq(cur, &channel),
        ConnClosed {
            driver: "Claude",
            stderr: &raw_stderr,
            mcp_servers: &state.mcp_servers,
            flags: &state.flags,
            events: &state.events,
        },
        |turn_gen, cancelled, error| {
            state.finish_turn_for_conn(turn_gen, &channel, false, cancelled, error, None)
        },
    )
    .await;
    // 即使旧连接未绑活跃轮次或已被替换，也只取消仍归属该退出通道的待决审批与提问。
    state.cancel_pending_requests(Some(&channel), false).await;
}

/// 仅唤醒归属退出通道的控制请求，杜绝旧通道退出误杀新通道正在进行的 initialize 握手。
fn wake_control_waiters(state: &ClaudeState, channel: &Arc<NdjsonChannel>, raw_stderr: &str) {
    let reason = exit_reason(state, raw_stderr);
    wake_control_waiters_with_reason(state, channel, reason);
}

fn wake_control_waiters_with_reason(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    reason: String,
) {
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let mut waiters = state
        .control_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut to_wake = Vec::new();
    let taken = std::mem::take(&mut *waiters);
    for (k, (ptr, tx)) in taken {
        if ptr == owner_ptr {
            to_wake.push(tx);
        } else {
            waiters.insert(k, (ptr, tx));
        }
    }
    drop(waiters);
    for waiter in to_wake {
        let _ = waiter.send(Err(ProviderError::Process(reason.clone())));
    }
}

pub(super) async fn handle_inbound_message(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) -> bool {
    let msg_type = str_field(msg, "type");
    if msg_type == Some("control_response") {
        resolve_control_response(state, channel, msg).await;
        return true;
    }
    let Some(conn_gen) = state.channel.generation_of(channel).await else {
        if msg_type == Some("control_request") {
            reject_control_request(channel, msg).await;
        }
        return true;
    };
    if msg_type == Some("control_request") {
        handle_control_request(state, channel, conn_gen, msg).await;
        return true;
    }
    if msg.get("rate_limits").is_some() || msg.get("rate_limit_info").is_some() {
        state.quota_cache.record_msg(msg);
    }
    let turn_state = state.flags.current_and_cancelled_for_conn(conn_gen);
    let turn_gen = turn_state.map(|(g, _)| g);
    let cancelled = turn_state.is_some_and(|(_, c)| c) || state.flags.is_stopped();
    let is_init = msg_type == Some("system") && str_field(msg, "subtype") == Some("init");
    if !is_init
        && (turn_gen.is_none()
            || (cancelled && msg_type != Some("result"))
            || Some(*state.sent_turn.lock().await) != turn_gen
            || state.flags.current_for_conn(conn_gen) != turn_gen)
    {
        return true;
    }
    let (events, finish) = state.parser.lock().await.push(msg);
    if !cancelled || is_init {
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if matches!(event, DriverEvent::ToolStarted { .. })
                && state.flags.is_active_uncancelled()
            {
                channel.observe_tool_start().await;
            }
            if state.events.send(event).is_err() {
                channel.shutdown().await;
                return false;
            }
        }
    }
    if let (Some(turn_gen), Some((ok, err, usage))) = (turn_gen, finish) {
        let meta = state.parser.lock().await.take_result_meta();
        let cancelled = state
            .flags
            .current_and_cancelled_for_conn(conn_gen)
            .is_some_and(|(g, c)| g == turn_gen && c)
            || state.flags.is_stopped()
            || meta.interrupted;
        let error = err
            .filter(|_| !cancelled)
            .map(|detail| result_error_with_code(&detail, meta.error_code, &state.mcp_servers));
        state
            .finish_turn_for_conn(turn_gen, channel, ok && !cancelled, cancelled, error, usage)
            .await;
    }
    true
}
