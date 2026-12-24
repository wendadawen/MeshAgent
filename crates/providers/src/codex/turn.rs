//! Codex 轮次启动、原生上下文压缩、中断与兜底强停看门狗。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload};
use serde_json::{Value, json};

use crate::codex::conn::{CodexState, LiveCodex};
use crate::codex::map::{approval_policy, build_turn_input, sandbox_policy};
use crate::session_kit::{append_stderr_detail, classify_driver_error};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{ProviderError, TurnInput};

const TURN_START_TIMEOUT: Duration = Duration::from_secs(20);
/// 严格小于服务端 3s `INTERRUPT_TIMEOUT`，为子进程回收与失败强停预留余量。
const TURN_INTERRUPT_TIMEOUT: Duration = Duration::from_millis(1500);

pub(super) async fn classify_codex_failure(
    state: &CodexState,
    live: Option<&LiveCodex>,
    err: &ProviderError,
    is_remote_rpc_rejection: bool,
    fallback: ErrorCode,
) -> ErrorPayload {
    let conn_exited = !is_remote_rpc_rejection && live.is_some_and(|conn| conn.rpc.is_closed());
    let stderr = match live {
        Some(conn) if conn_exited => conn.rpc.stderr_snapshot().await,
        _ => String::new(),
    };
    classify_driver_error(err, conn_exited, &stderr, fallback, &state.mcp_servers)
}

pub(super) async fn run_compact(state: Arc<CodexState>, turn_gen: u64) {
    if !state.flags.running(turn_gen) {
        finish_cancelled_compact(&state, turn_gen).await;
        return;
    }
    let live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            finish_cancelled_compact(&state, turn_gen).await;
            return;
        }
        res = state.ensure_ready() => match res {
            Ok(live) => live,
            Err(err) => {
                if state.flags.was_cancelled(turn_gen) {
                    finish_cancelled_compact(&state, turn_gen).await;
                } else {
                    let payload = classify_codex_failure(
                        &state,
                        None,
                        &err,
                        false,
                        ErrorCode::ProviderUnavailable,
                    )
                    .await;
                    state.finish_turn(turn_gen, false, false, Some(payload)).await;
                }
                return;
            }
        }
    };
    run_compact_with_live(&state, turn_gen, live).await;
}

pub(super) async fn run_compact_with_live(
    state: &Arc<CodexState>,
    turn_gen: u64,
    live: Arc<LiveCodex>,
) {
    if !state.flags.running(turn_gen) {
        finish_cancelled_compact(state, turn_gen).await;
        return;
    }
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        if state.flags.was_cancelled(turn_gen) {
            finish_cancelled_compact(state, turn_gen).await;
        } else {
            let err = ProviderError::Process("Codex 连接在发送前已断开".into());
            let payload =
                classify_codex_failure(state, Some(&live), &err, false, ErrorCode::AgentExited)
                    .await;
            state
                .finish_turn(turn_gen, false, false, Some(payload))
                .await;
        }
        return;
    }
    let waiter = match live
        .rpc
        .start_call(
            "thread/compact/start",
            json!({ "threadId": live.thread_id }),
        )
        .await
    {
        Ok(waiter) => waiter,
        Err(err) => {
            state.detach_live(&live).await;
            if state.flags.was_cancelled(turn_gen) {
                finish_cancelled_compact(state, turn_gen).await;
            } else {
                let payload =
                    classify_codex_failure(state, Some(&live), &err, false, ErrorCode::TurnFailed)
                        .await;
                state
                    .finish_turn(turn_gen, false, false, Some(payload))
                    .await;
            }
            return;
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            state.detach_live(&live).await;
            finish_cancelled_compact(state, turn_gen).await;
            return;
        }
        res = tokio::time::timeout(TURN_START_TIMEOUT, waiter.wait()) => match res {
            Ok(inner) => inner,
            Err(_) => Err(RpcFailure::Local(ProviderError::Process(
                "JSON-RPC 调用 `thread/compact/start` 超时".into(),
            ))),
        }
    };
    match outcome {
        Ok(_) => {
            // 仅当本轮被 mark_cancelled/stop 取消时才关停连接，绝不因先到达的正常 turn/completed 误杀健康 app-server。
            if state.flags.was_cancelled(turn_gen) {
                state.detach_live(&live).await;
                finish_cancelled_compact(state, turn_gen).await;
            }
        }
        Err(failure) => {
            let is_remote = matches!(failure, RpcFailure::Remote(_)) && !live.rpc.is_closed();
            if !is_remote {
                state.detach_live(&live).await;
            }
            if state.flags.was_cancelled(turn_gen) {
                finish_cancelled_compact(state, turn_gen).await;
            } else if state.flags.running(turn_gen) {
                let err: ProviderError = failure.into();
                let payload = classify_codex_failure(
                    state,
                    Some(&live),
                    &err,
                    is_remote,
                    ErrorCode::TurnFailed,
                )
                .await;
                state
                    .finish_turn(turn_gen, false, false, Some(payload))
                    .await;
            }
        }
    }
}

async fn finish_cancelled_compact(state: &CodexState, turn_gen: u64) {
    if state.flags.current() == Some(turn_gen) && state.flags.was_cancelled(turn_gen) {
        state.finish_turn(turn_gen, false, true, None).await;
    }
}

pub(super) async fn start_turn(
    state: &Arc<CodexState>,
    turn_gen: u64,
    input: &TurnInput,
) -> Result<(), ProviderError> {
    let live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            return Err(ProviderError::Process("已打断".into()));
        }
        res = state.ensure_ready() => res?,
    };
    if !state.flags.running(turn_gen) {
        return Err(ProviderError::Process("已打断".into()));
    }
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        return Err(ProviderError::Process(if state.flags.running(turn_gen) {
            "Codex 连接在发送前已断开".into()
        } else {
            "已打断".into()
        }));
    }
    tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            return Err(ProviderError::Process("已打断".into()));
        }
        () = live.rpc.begin_turn() => {}
    }
    if !state.flags.running(turn_gen) {
        return Err(ProviderError::Process("已打断".into()));
    }
    let model = state.model.lock().await.clone();
    let effort = state.effort.lock().await.clone();
    let fast = *state.fast.lock().await;
    let policy = approval_policy(*state.permission.lock().await);
    let mut params = json!({
        "threadId": live.thread_id,
        "input": build_turn_input(input),
        "approvalPolicy": policy,
        "sandboxPolicy": sandbox_policy(),
    });
    if !model.trim().is_empty() && model != "default" {
        params["model"] = Value::String(model);
    }
    if let Some(eff) = effort.filter(|e| !e.trim().is_empty()) {
        params["effort"] = Value::String(eff);
    }
    params["serviceTier"] = Value::String(if fast { "fast" } else { "default" }.to_string());
    {
        let mut gate = state.start_gate.lock().await;
        if !state.flags.running(turn_gen) {
            return Err(ProviderError::Process("已打断".into()));
        }
        *gate = Some(Default::default());
    }
    let waiter = match live.rpc.start_call("turn/start", params).await {
        Ok(w) => w,
        Err(err) => {
            let stderr = live.rpc.stderr_snapshot().await;
            state.detach_live(&live).await;
            return Err(ProviderError::Process(append_stderr_detail(
                &err.to_string(),
                &stderr,
            )));
        }
    };
    let res = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            // turn/start 已发出但尚未拿到 turn.id，必须摘槽关停防止孤儿原生轮次残留。
            state.detach_live(&live).await;
            return Err(ProviderError::Process("已打断".into()));
        }
        timed = tokio::time::timeout(TURN_START_TIMEOUT, waiter.wait()) => match timed {
            Ok(Ok(res)) => res,
            Ok(Err(RpcFailure::Remote(err))) if !live.rpc.is_closed() => return Err(err),
            Ok(Err(failure)) => {
                let err: ProviderError = failure.into();
                let stderr = live.rpc.stderr_snapshot().await;
                state.detach_live(&live).await;
                return Err(ProviderError::Process(append_stderr_detail(
                    &err.to_string(),
                    &stderr,
                )));
            }
            Err(_) => {
                state.detach_live(&live).await;
                return Err(ProviderError::Process("JSON-RPC 调用 `turn/start` 超时".into()));
            }
        }
    };
    let tid = res
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ProviderError::Process("Codex turn/start 未返回 turn.id".into()))?;
    let cancelled = {
        let _gate = state.start_gate.lock().await;
        if state.flags.current() != Some(turn_gen) {
            return Ok(());
        }
        *state.active_turn_id.lock().await = Some(tid.to_string());
        state.flags.was_cancelled(turn_gen)
    };
    super::routing::replay(state, &live.rpc, turn_gen).await;
    if cancelled && state.flags.current() == Some(turn_gen) {
        interrupt_live_turn(state, &live, turn_gen, tid).await;
    }
    Ok(())
}

/// 发送原生 `turn/interrupt`（<= 2s）：失败时摘槽关停后再收尾；成功时挂接后台 `cancel_grace` 兜底强停。
pub(super) async fn interrupt_live_turn(
    state: &Arc<CodexState>,
    live: &Arc<LiveCodex>,
    turn_gen: u64,
    turn_id: &str,
) {
    let children = live.rpc.turn_children().await;
    let ok = if state.flags.current() == Some(turn_gen) {
        !live.rpc.is_closed()
            && live
                .rpc
                .call(
                    "turn/interrupt",
                    json!({ "threadId": live.thread_id, "turnId": turn_id }),
                    Some(TURN_INTERRUPT_TIMEOUT),
                )
                .await
                .is_ok()
    } else {
        true
    };
    if let Some(children) = children {
        children.reap().await;
    }
    if state.flags.current() != Some(turn_gen) {
        return;
    }
    if !ok {
        state.detach_live(live).await;
        state.finish_turn(turn_gen, false, true, None).await;
        return;
    }
    spawn_cancel_grace(Arc::clone(state), turn_gen);
}

fn spawn_cancel_grace(state: Arc<CodexState>, turn_gen: u64) {
    let grace = Duration::from_millis(state.cancel_grace_ms.load(Ordering::SeqCst));
    tokio::spawn(async move {
        if tokio::time::timeout(grace, state.flags.wait_finished(turn_gen))
            .await
            .is_err()
            && state.flags.current() == Some(turn_gen)
        {
            let _ = state
                .conn
                .detach_for_turn_and_shutdown(&state.flags, turn_gen, &state.events)
                .await;
            state.finish_turn(turn_gen, false, true, None).await;
        }
    });
}
