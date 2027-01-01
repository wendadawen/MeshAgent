//! Codex 轮次启动、原生上下文压缩、中断与兜底强停看门狗。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload};
use serde_json::{Value, json};

use crate::codex::conn::{CodexState, LiveCodex};
use crate::codex::error_map::classify_codex_error;
use crate::codex::map::{approval_policy, build_turn_input, sandbox_policy};
use crate::session_kit::{
    append_stderr_detail, classify_driver_error, redacted_error, spawn_cancel_grace,
};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{ProviderError, TurnInput};

const TURN_START_TIMEOUT: Duration = Duration::from_secs(20);
/// 严格小于服务端 3s `INTERRUPT_TIMEOUT`，为子进程回收与失败强停预留余量。
const TURN_INTERRUPT_TIMEOUT: Duration = Duration::from_millis(1500);

/// 解包 `ProviderError` 内部原始错误文本，避免 `Display` 前缀干扰内嵌 JSON 错误码解析。
fn raw_provider_error_detail(err: &ProviderError) -> &str {
    match err {
        ProviderError::Unavailable(msg)
        | ProviderError::Process(msg)
        | ProviderError::Unsupported(msg)
        | ProviderError::InvalidInput(msg) => msg.as_str(),
    }
}

pub(super) async fn classify_codex_failure(
    state: &CodexState,
    live: Option<&LiveCodex>,
    err: &ProviderError,
    is_remote_rpc_rejection: bool,
    fallback: ErrorCode,
) -> ErrorPayload {
    if is_remote_rpc_rejection {
        let classified =
            classify_codex_error(&Value::String(raw_provider_error_detail(err).to_owned()));
        let code = if classified.code == ErrorCode::TurnFailed {
            fallback
        } else {
            classified.code
        };
        return redacted_error(code, &classified.detail, &state.mcp_servers);
    }
    if matches!(err, ProviderError::InvalidInput(_)) {
        return redacted_error(
            ErrorCode::TurnFailed,
            raw_provider_error_detail(err),
            &state.mcp_servers,
        );
    }
    let conn_exited = live.is_some_and(|conn| conn.rpc.is_closed());
    let stderr = match live {
        Some(conn) if conn_exited => conn.rpc.stderr_snapshot().await,
        _ => String::new(),
    };
    if !conn_exited
        && matches!(err, ProviderError::Process(detail) if !crate::session_kit::is_channel_exit_detail(detail))
    {
        let classified =
            classify_codex_error(&Value::String(raw_provider_error_detail(err).to_owned()));
        if classified.code != ErrorCode::TurnFailed || classified.reset_thread {
            return redacted_error(classified.code, &classified.detail, &state.mcp_servers);
        }
    }
    classify_driver_error(err, conn_exited, &stderr, fallback, &state.mcp_servers)
}

async fn detach_for_turn(state: &CodexState, turn_gen: u64) {
    let _ = state
        .conn
        .detach_for_turn_and_shutdown(&state.flags, turn_gen, &state.events)
        .await;
}

/// 仅当本轮 `/compact` 被取消且尚未绑定原生 `turnId` 时才拆链收尾，避免误杀已转入原生 `turn/interrupt` 的连接。
async fn cancel_compact_if_unbound(state: &CodexState, turn_gen: u64) {
    let unbound = {
        let _gate = state.start_gate.lock().await;
        state.flags.current() == Some(turn_gen)
            && state.flags.was_cancelled(turn_gen)
            && state.active_turn_id.lock().await.is_none()
    };
    if unbound {
        detach_for_turn(state, turn_gen).await;
        finish_cancelled_compact(state, turn_gen).await;
    }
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
    // 发包前先排空旧轮残留的入站通知，再延迟置位 `compacting`，杜绝旧 `turn/started`/`turn/completed` 被误认领；
    // 发包前取消尚未向服务端发出压缩请求，直接收尾并保持连接存活。
    let flushed = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            finish_cancelled_compact(state, turn_gen).await;
            return;
        }
        res = live.rpc.flush_inbound() => res,
    };
    if let Err(err) = flushed {
        detach_for_turn(state, turn_gen).await;
        if state.flags.was_cancelled(turn_gen) {
            finish_cancelled_compact(state, turn_gen).await;
        } else {
            let payload =
                classify_codex_failure(state, Some(&live), &err, false, ErrorCode::AgentExited)
                    .await;
            state
                .finish_turn(turn_gen, false, false, Some(payload))
                .await;
        }
        return;
    }
    {
        let _gate = state.start_gate.lock().await;
        if !state.flags.running(turn_gen) {
            drop(_gate);
            finish_cancelled_compact(state, turn_gen).await;
            return;
        }
        state.compacting.store(true, Ordering::SeqCst);
    }
    let waiter = match tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            cancel_compact_if_unbound(state, turn_gen).await;
            return;
        }
        res = live.rpc.start_call(
            "thread/compact/start",
            json!({ "threadId": live.thread_id }),
        ) => res,
    } {
        Ok(waiter) => waiter,
        Err(err) => {
            detach_for_turn(state, turn_gen).await;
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
            cancel_compact_if_unbound(state, turn_gen).await;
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
            // 仅当本轮被取消且尚未拿到原生 turnId 时才拆链，绝不因先到达的正常 turn/completed 误杀健康连接。
            if state.flags.was_cancelled(turn_gen) {
                cancel_compact_if_unbound(state, turn_gen).await;
            }
        }
        Err(failure) => {
            let is_remote = matches!(failure, RpcFailure::Remote(_)) && !live.rpc.is_closed();
            if is_remote {
                if state.flags.was_cancelled(turn_gen) {
                    state.finish_turn(turn_gen, false, true, None).await;
                } else if state.flags.running(turn_gen) {
                    let err: ProviderError = failure.into();
                    finish_remote_turn_rejection(state, turn_gen, &live, &err).await;
                }
                return;
            }
            detach_for_turn(state, turn_gen).await;
            if state.flags.was_cancelled(turn_gen) {
                finish_cancelled_compact(state, turn_gen).await;
            } else if state.flags.running(turn_gen) {
                let err: ProviderError = failure.into();
                let payload =
                    classify_codex_failure(state, Some(&live), &err, false, ErrorCode::TurnFailed)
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

pub(super) async fn run_turn(state: &Arc<CodexState>, turn_gen: u64, input: &TurnInput) {
    let mut live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
        res = state.ensure_ready() => match res {
            Ok(live) => live,
            Err(err) => {
                finish_start_failure(state, turn_gen, None, &err, ErrorCode::ProviderUnavailable)
                    .await;
                return;
            }
        }
    };
    if !state.flags.running(turn_gen) {
        state.finish_turn(turn_gen, false, true, None).await;
        return;
    }
    let model = state.model.lock().await.clone();
    let effort = state.effort.lock().await.clone();
    // 持久线程曾下发显式 model/effort 后切回 default/None 时，先拆链重建避免沿用旧覆盖。
    if live.needs_reset_for(&model, effort.as_deref()).await {
        state
            .conn
            .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &live), &state.events, &state.flags)
            .await;
        live = tokio::select! {
            biased;
            _ = state.flags.wait_cancelled(turn_gen) => {
                state.finish_turn(turn_gen, false, true, None).await;
                return;
            }
            res = state.ensure_ready() => match res {
                Ok(rebuilt) => rebuilt,
                Err(err) => {
                    finish_start_failure(
                        state,
                        turn_gen,
                        None,
                        &err,
                        ErrorCode::ProviderUnavailable,
                    )
                    .await;
                    return;
                }
            }
        };
        if !state.flags.running(turn_gen) {
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
    }
    let Some(conn_gen) = state.conn.bind_turn(&live, &state.flags, turn_gen).await else {
        let err = ProviderError::Process("Codex 连接在发送前已断开".into());
        finish_start_failure(state, turn_gen, Some(&live), &err, ErrorCode::AgentExited).await;
        return;
    };
    tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
        () = live.rpc.begin_turn() => {}
    }
    if !state.flags.running(turn_gen) {
        state.finish_turn(turn_gen, false, true, None).await;
        return;
    }
    let fast = *state.fast.lock().await;
    let policy = approval_policy(*state.permission.lock().await);
    let mut params = json!({
        "threadId": live.thread_id,
        "input": build_turn_input(input),
        "approvalPolicy": policy,
        "sandboxPolicy": sandbox_policy(),
    });
    let explicit_model = crate::codex::conn::explicit_codex_model(&model);
    if let Some(ref m) = explicit_model {
        params["model"] = Value::String(m.clone());
    }
    let explicit_effort = crate::session_kit::trim_non_empty(effort.as_deref());
    if let Some(ref eff) = explicit_effort {
        params["effort"] = Value::String(eff.clone());
    }
    params["serviceTier"] = Value::String(if fast { "fast" } else { "default" }.to_string());
    live.record_override(explicit_model, explicit_effort).await;
    {
        let mut gate = state.start_gate.lock().await;
        if !state.flags.running(turn_gen) {
            drop(gate);
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
        *gate = Some(Default::default());
    }
    let waiter = match tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            detach_for_turn(state, turn_gen).await;
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
        res = live.rpc.start_call("turn/start", params) => res,
    } {
        Ok(w) => w,
        Err(err) => {
            let stderr = live.rpc.stderr_snapshot().await;
            detach_for_turn(state, turn_gen).await;
            let detailed = ProviderError::Process(append_stderr_detail(&err.to_string(), &stderr));
            finish_start_failure(
                state,
                turn_gen,
                Some(&live),
                &detailed,
                ErrorCode::TurnFailed,
            )
            .await;
            return;
        }
    };
    let res = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            // turn/start 已发出但尚未拿到 turn.id，按轮号门控摘槽关停防止孤儿原生轮次残留。
            detach_for_turn(state, turn_gen).await;
            state.finish_turn(turn_gen, false, true, None).await;
            return;
        }
        timed = tokio::time::timeout(TURN_START_TIMEOUT, waiter.wait()) => match timed {
            Ok(Ok(res)) => res,
            Ok(Err(RpcFailure::Remote(err))) if !live.rpc.is_closed() => {
                finish_remote_turn_rejection(state, turn_gen, &live, &err).await;
                return;
            }
            Ok(Err(failure)) => {
                let err: ProviderError = failure.into();
                let stderr = live.rpc.stderr_snapshot().await;
                detach_for_turn(state, turn_gen).await;
                let detailed =
                    ProviderError::Process(append_stderr_detail(&err.to_string(), &stderr));
                finish_start_failure(state, turn_gen, Some(&live), &detailed, ErrorCode::TurnFailed)
                    .await;
                return;
            }
            Err(_) => {
                detach_for_turn(state, turn_gen).await;
                let err = ProviderError::Process("JSON-RPC 调用 `turn/start` 超时".into());
                finish_start_failure(state, turn_gen, Some(&live), &err, ErrorCode::TurnFailed)
                    .await;
                return;
            }
        }
    };
    let Some(tid) = res
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        // 缺失或非字符串 turn.id 意味着连接已处于孤儿在途轮次失步状态，必须立即摘槽关停防下轮复用。
        detach_for_turn(state, turn_gen).await;
        let err = ProviderError::Process("Codex turn/start 未返回 turn.id".into());
        finish_start_failure(state, turn_gen, Some(&live), &err, ErrorCode::TurnFailed).await;
        return;
    };
    let cancelled = {
        let _gate = state.start_gate.lock().await;
        if state.flags.current_for_conn(conn_gen) != Some(turn_gen) {
            return;
        }
        *state.active_turn_id.lock().await = Some(tid.to_string());
        input.accepted(&state.events);
        state.flags.was_cancelled(turn_gen)
    };
    super::routing::replay(state, &live.rpc, conn_gen, turn_gen).await;
    if cancelled && state.flags.current_for_conn(conn_gen) == Some(turn_gen) {
        interrupt_live_turn(state, &live, turn_gen, tid).await;
    }
}

async fn finish_start_failure(
    state: &CodexState,
    turn_gen: u64,
    live: Option<&LiveCodex>,
    err: &ProviderError,
    fallback: ErrorCode,
) {
    let cancelled = state.flags.was_cancelled(turn_gen);
    let error = if cancelled {
        None
    } else {
        Some(classify_codex_failure(state, live, err, false, fallback).await)
    };
    state.finish_turn(turn_gen, false, cancelled, error).await;
}

async fn finish_remote_turn_rejection(
    state: &CodexState,
    turn_gen: u64,
    live: &LiveCodex,
    err: &ProviderError,
) {
    if state.flags.was_cancelled(turn_gen) {
        state.finish_turn(turn_gen, false, true, None).await;
        return;
    }
    let classified =
        classify_codex_error(&Value::String(raw_provider_error_detail(err).to_owned()));
    let payload = redacted_error(classified.code, &classified.detail, &state.mcp_servers);
    let detached = if classified.reset_thread {
        state
            .detach_stale_for_reset(&live.rpc, Some(classified.detail))
            .await
            .map(|(detached, _)| detached)
    } else {
        None
    };
    state
        .finish_turn(turn_gen, false, false, Some(payload))
        .await;
    if let Some(detached) = detached {
        state
            .conn
            .shutdown_detached(detached, &state.events, &state.flags)
            .await;
    }
}

/// 发送原生 `turn/interrupt`（<= 2s）：失败时按轮号门控摘槽关停后再收尾；成功时挂接后台 `cancel_grace` 兜底强停。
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
        detach_for_turn(state, turn_gen).await;
        state.finish_turn(turn_gen, false, true, None).await;
        return;
    }
    spawn_codex_cancel_grace(Arc::clone(state), turn_gen);
}

fn spawn_codex_cancel_grace(state: Arc<CodexState>, turn_gen: u64) {
    let grace = Duration::from_millis(state.cancel_grace_ms.load(Ordering::SeqCst));
    spawn_cancel_grace(
        state,
        |s| &s.flags,
        turn_gen,
        grace,
        |state, turn_gen| async move {
            detach_for_turn(&state, turn_gen).await;
            state.finish_turn(turn_gen, false, true, None).await;
        },
    );
}
