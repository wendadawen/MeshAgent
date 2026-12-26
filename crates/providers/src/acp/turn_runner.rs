//! ACP 单轮执行器：准备常驻连接、派发 `session/prompt`、响应原生插话与收尾错误分类。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::conn::{AcpState, LiveConn, SteerHandle, SyncOutcome};
use super::map::{build_prompt_blocks, parse_prompt_usage, stop_reason_error};
use super::prompt::ActivePrompt;
use super::question_flow::cancel_pending_questions_for_turn;
use super::turn_drain::{SteerNext, cancel_and_drain, merge_turn_usage, next_steered_waiter};
use crate::session_kit::{
    STOP_DRAIN_TIMEOUT, classify_driver_error, is_channel_exit_detail, redacted_error,
};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{ProviderError, TurnInput};

pub(super) const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_millis(1500);

enum AcpTurnError {
    Driver(ProviderError),
    RemoteRpc(ProviderError),
}

impl From<ProviderError> for AcpTurnError {
    fn from(err: ProviderError) -> Self {
        Self::Driver(err)
    }
}

pub(super) async fn run_turn(
    state: Arc<AcpState>,
    input: TurnInput,
    turn_gen: u64,
    cancel_grace: Duration,
) {
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace).await;
    {
        let mut steer = state.active_steer.lock().await;
        if steer.as_ref().is_some_and(|h| h.turn_gen == turn_gen) {
            steer.take();
        }
    }
    let prompt = state.active_prompt.lock().await.take();
    let _ = tokio::time::timeout(STOP_DRAIN_TIMEOUT, async {
        state.cancel_pending_approvals_for_turn(turn_gen).await;
        cancel_pending_questions_for_turn(&state, turn_gen).await;
    })
    .await;

    let cancelled = state.flags.was_cancelled(turn_gen);
    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage)) if stop_reason == "cancelled" || cancelled => {
            (false, true, None, usage)
        }
        Ok((stop_reason, usage)) => match stop_reason_error(&stop_reason) {
            Some(err) => (false, false, Some(err), usage),
            None => {
                if let Some(p) = prompt {
                    p.finish();
                }
                (true, false, None, usage)
            }
        },
        Err(_) if cancelled => (false, true, None, None),
        Err(AcpTurnError::RemoteRpc(err)) => {
            let error = redacted_error(ErrorCode::TurnFailed, &err.to_string(), &state.mcp_servers);
            (false, false, Some(error), None)
        }
        Err(AcpTurnError::Driver(err)) => {
            // 未进入 prompt 阶段时的远端 RPC 拒绝（如 session/new -32602）不可因槽位为空误判 AgentExited。
            let conn_closed = match prompt.as_ref() {
                Some(p) => p.connection_closed(),
                None => {
                    matches!(&err, ProviderError::Process(detail) if is_channel_exit_detail(detail))
                }
            };
            let stderr = match prompt.as_ref() {
                Some(p) if conn_closed => p.stderr_snapshot().await,
                _ => String::new(),
            };
            let error = classify_driver_error(
                &err,
                conn_closed,
                &stderr,
                ErrorCode::TurnFailed,
                &state.mcp_servers,
            );
            (false, false, Some(error), None)
        }
    };
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    state.finish_turn(turn_gen, ok, interrupted, error, usage);
}

async fn prepare_live_for_turn(
    state: &Arc<AcpState>,
    turn_gen: u64,
) -> Result<Option<Arc<LiveConn>>, ProviderError> {
    state.reset_allow_always_conn().await;
    if !state.flags.running(turn_gen) {
        return Ok(None);
    }
    let mut live = state.ensure_ready().await?;
    if !state.flags.running(turn_gen) {
        return Ok(None);
    }
    if matches!(state.sync_model(&live).await?, SyncOutcome::NeedsReconnect) {
        {
            let _ready = state.ready_gate.lock().await;
            state
                .conn
                .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &live), &state.events, &state.flags)
                .await;
        }
        live = state.ensure_ready().await?;
        if !state.flags.running(turn_gen) {
            return Ok(None);
        }
    }
    // 复用常驻连接开始新一轮前，先排空上一轮迟到或空闲期间的入站帧，防止串入本轮。
    live.rpc.flush_inbound().await?;
    live.rpc.begin_turn().await;
    if state
        .conn
        .bind_turn(&live, &state.flags, turn_gen)
        .await
        .is_none()
    {
        if !state.flags.running(turn_gen) {
            return Ok(None);
        }
        return Err(ProviderError::Process("底层常驻进程意外退出".into()));
    }
    Ok(Some(live))
}

async fn execute_turn(
    state: &Arc<AcpState>,
    input: &TurnInput,
    turn_gen: u64,
    cancel_grace: Duration,
) -> Result<(String, Option<TurnUsage>), AcpTurnError> {
    let live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            return Ok(("cancelled".into(), None));
        }
        res = prepare_live_for_turn(state, turn_gen) => match res? {
            Some(live) => live,
            None => return Ok(("cancelled".into(), None)),
        },
    };
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));
    let blocks = build_prompt_blocks(input);
    if !state.flags.running(turn_gen) {
        return Ok(("cancelled".into(), None));
    }
    let mut current_waiter = live
        .rpc
        .start_call(
            "session/prompt",
            json!({ "sessionId": live.session_id, "prompt": blocks }),
        )
        .await?;
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    if live.native_steer {
        let mut guard = state.active_steer.lock().await;
        if state.flags.running(turn_gen) {
            *guard = Some(SteerHandle {
                turn_gen,
                rpc: Arc::clone(&live.rpc),
                session_id: live.session_id.clone(),
                tx: steer_tx,
            });
        }
    }
    if !state.flags.running(turn_gen) && !state.flags.is_stopped() && !live.rpc.is_closed() {
        let _ = tokio::time::timeout(
            CANCEL_NOTIFY_TIMEOUT,
            live.rpc
                .notify("session/cancel", json!({ "sessionId": live.session_id })),
        )
        .await;
    }
    let mut total_usage: Option<TurnUsage> = None;
    let mut first_abnormal_reason: Option<String> = None;
    let mut missing_reason = false;
    let (reason, usage) = loop {
        // 正常推理不限时；仅打断后等待全部在途 prompt（含已派发插话）在 cancel_grace 内收敛，超时断连重建。
        let mut wait_fut = std::pin::pin!(current_waiter.wait());
        let result = tokio::select! {
            biased;
            _ = state.flags.wait_cancelled(turn_gen) => {
                cancel_and_drain(
                    state,
                    &live.rpc,
                    cancel_grace,
                    async { (&mut wait_fut).await.ok() },
                    &mut steer_rx,
                    &mut total_usage,
                )
                .await;
                return Ok(("cancelled".into(), total_usage));
            }
            res = &mut wait_fut => res,
        };
        // 无论管道是否刚 EOF，必须先排空已入队的尾部通知，杜绝最后一段回复被吞。
        let drained = live.rpc.drain_inbound_on_turn_end().await;
        if result.is_ok() {
            drained?;
        }
        let res = match result {
            Ok(v) => v,
            Err(failure) => {
                let mut steer = state.active_steer.lock().await;
                if steer.as_ref().is_some_and(|h| h.turn_gen == turn_gen) {
                    steer.take();
                }
                drop(steer);
                // 若已有并发插话被派发到同一连接，断连重建避免悬挂 prompt 污染下一轮。
                if steer_rx.try_recv().is_ok() {
                    live.rpc.shutdown().await;
                }
                return Err(match failure {
                    RpcFailure::Remote(err) => AcpTurnError::RemoteRpc(err),
                    RpcFailure::Local(err) => AcpTurnError::Driver(err),
                });
            }
        };
        merge_turn_usage(&mut total_usage, parse_prompt_usage(&res));
        match res
            .get("stopReason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some("end_turn") => {}
            Some(other) => {
                if first_abnormal_reason.is_none() {
                    first_abnormal_reason = Some(other.to_owned());
                }
            }
            None => missing_reason = true,
        }
        // 锁内只摘队列项，锁外等待写帧结果并响应取消/超时。
        match next_steered_waiter(
            state,
            &live.rpc,
            turn_gen,
            cancel_grace,
            &mut steer_rx,
            &mut total_usage,
        )
        .await
        {
            SteerNext::Waiter(waiter) => {
                current_waiter = waiter;
                continue;
            }
            SteerNext::Cancelled => return Ok(("cancelled".into(), total_usage)),
            SteerNext::None => {}
        }
        if let Some(abnormal) = first_abnormal_reason {
            break (abnormal, total_usage);
        }
        if missing_reason {
            return Err(AcpTurnError::Driver(ProviderError::Process(
                "ACP session/prompt 响应缺少有效的 stopReason 字段".into(),
            )));
        }
        break ("end_turn".to_owned(), total_usage);
    };
    Ok((reason, usage))
}
