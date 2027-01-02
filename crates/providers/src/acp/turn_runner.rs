//! ACP 单轮执行器：准备常驻连接、派发 `session/prompt`、响应原生插话与收尾错误分类。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::{ErrorCode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::debug;

use super::conn::{
    AcpState, DesiredModel, LiveConn, SteerHandle, SteerPrompt, SteerSubmission, SyncOutcome,
};
use super::map::{build_prompt_blocks, parse_prompt_usage, stop_reason_error};
use super::prompt::ActivePrompt;
use super::question_flow::cancel_pending_questions_for_turn;
use super::turn_drain::{
    MAX_STEER_INTERACTION_RETRIES, PromptOutcome, RetrySteer, cancel_and_drain, following_steer,
    has_midturn_retry, is_steer_blocked_by_interaction, send_pending_steer, spawn_prompt_waiter,
    wait_midturn_retry_trigger,
};
use crate::session_kit::{
    STOP_DRAIN_TIMEOUT, classify_driver_error, is_channel_exit_detail, merge_turn_usage,
    redacted_error,
};
use crate::stdio::jsonrpc::RpcFailure;
use crate::traits::{ProviderError, TurnInput, report_steer};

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
    desired: (u64, DesiredModel),
) {
    let mut usage = None;
    let outcome = execute_turn(&state, &input, turn_gen, cancel_grace, &desired, &mut usage).await;
    if outcome.as_ref().is_ok_and(|reason| reason != "cancelled") {
        input.accepted(&state.events);
    }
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
    let (ok, interrupted, error) = match outcome {
        Ok(stop_reason) if stop_reason == "cancelled" || cancelled => (false, true, None),
        Ok(stop_reason) => match stop_reason_error(&stop_reason) {
            Some(err) => (false, false, Some(err)),
            None => {
                if let Some(p) = prompt {
                    p.finish();
                }
                (true, false, None)
            }
        },
        Err(_) if cancelled => (false, true, None),
        Err(AcpTurnError::RemoteRpc(err)) => {
            let error = redacted_error(ErrorCode::TurnFailed, &err.to_string(), &state.mcp_servers);
            (false, false, Some(error))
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
            (false, false, Some(error))
        }
    };
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    state.finish_turn(turn_gen, ok, interrupted, error, usage);
}

async fn prepare_live_for_turn(
    state: &Arc<AcpState>,
    turn_gen: u64,
    desired: &(u64, DesiredModel),
) -> Result<Option<Arc<LiveConn>>, ProviderError> {
    state.reset_allow_always_conn().await;
    if !state.flags.running(turn_gen) {
        return Ok(None);
    }
    let mut live = state.ensure_ready_for(&desired.1).await?;
    // 开轮前已发出的空闲切换在 ready_gate 内完成确认，之后的选择只影响下一轮。
    let desired = {
        let confirmed = state.desired_model.lock().await;
        if state.desired_model_seq.load(Ordering::SeqCst) <= desired.0 {
            confirmed.clone()
        } else {
            desired.1.clone()
        }
    };
    if !state.flags.running(turn_gen) {
        return Ok(None);
    }
    if matches!(
        state.sync_model_to(&live, &desired).await?,
        SyncOutcome::NeedsReconnect
    ) {
        {
            let _ready = state.ready_gate.lock().await;
            state
                .conn
                .detach_if_and_shutdown(|cur| Arc::ptr_eq(cur, &live), &state.events, &state.flags)
                .await;
        }
        live = state.ensure_ready_for(&desired).await?;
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

fn record_stop_reason(
    res: &Value,
    first_abnormal_reason: &mut Option<String>,
    missing_reason: &mut bool,
) {
    match res
        .get("stopReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some("end_turn") => {}
        Some(other) => {
            if first_abnormal_reason.is_none() {
                *first_abnormal_reason = Some(other.to_owned());
            }
        }
        None => *missing_reason = true,
    }
}

async fn execute_turn(
    state: &Arc<AcpState>,
    input: &TurnInput,
    turn_gen: u64,
    cancel_grace: Duration,
    desired: &(u64, DesiredModel),
    total_usage: &mut Option<TurnUsage>,
) -> Result<String, AcpTurnError> {
    let live = tokio::select! {
        biased;
        _ = state.flags.wait_cancelled(turn_gen) => {
            return Ok("cancelled".into());
        }
        res = prepare_live_for_turn(state, turn_gen,desired) => match res? {
            Some(live) => live,
            None => return Ok("cancelled".into()),
        },
    };
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));
    let blocks = build_prompt_blocks(input);
    if !state.flags.running(turn_gen) {
        return Ok("cancelled".into());
    }
    let first_waiter = live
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
                following: None,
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

    let mut incoming: JoinSet<Option<SteerSubmission>> = JoinSet::new();
    let mut inflight: JoinSet<PromptOutcome> = JoinSet::new();
    let mut retry: Option<RetrySteer> = None;
    spawn_prompt_waiter(
        &mut inflight,
        false,
        SteerPrompt::default(),
        0,
        0,
        first_waiter,
    );

    let mut first_abnormal_reason: Option<String> = None;
    let mut missing_reason = false;
    let mut steer_closed = false;

    loop {
        if inflight.is_empty() && incoming.is_empty() {
            if first_abnormal_reason.as_deref() != Some("cancelled") && retry.is_some() {
                send_pending_steer(
                    state,
                    &live.rpc,
                    &live.session_id,
                    turn_gen,
                    true,
                    &mut retry,
                    &mut inflight,
                )
                .await?;
                continue;
            }
            let next_rx = {
                let mut guard = state.active_steer.lock().await;
                steer_rx.try_recv().ok().or_else(|| {
                    if guard.as_ref().is_some_and(|h| h.turn_gen == turn_gen) {
                        guard.take();
                    }
                    None
                })
            };
            if let Some(rx) = next_rx {
                incoming.spawn(async move { rx.await.ok().flatten() });
                continue;
            }
            break;
        }

        let midturn_retry = has_midturn_retry(&retry);
        tokio::select! {
            biased;
            _ = state.flags.wait_cancelled(turn_gen) => {
                cancel_and_drain(
                    state,
                    &live.rpc,
                    cancel_grace,
                    &mut incoming,
                    &mut inflight,
                    &mut steer_rx,
                    total_usage,
                )
                .await;
                return Ok("cancelled".into());
            }
            Some(joined) = inflight.join_next(), if !inflight.is_empty() => {
                let Ok(outcome) = joined else {
                    continue;
                };
                match outcome.res {
                    Ok(res) => {
                        merge_turn_usage(total_usage, parse_prompt_usage(&res));
                        live.rpc.drain_inbound_on_turn_end().await?;
                        record_stop_reason(&res, &mut first_abnormal_reason, &mut missing_reason);
                        if outcome.is_steer && first_abnormal_reason.is_none() {
                            retry = following_steer(state).await;
                            if retry.is_some() {
                                send_pending_steer(
                                    state, &live.rpc, &live.session_id, turn_gen, false, &mut retry, &mut inflight,
                                ).await?;
                            }
                        }
                    }
                    Err(RpcFailure::Remote(ref err))
                        if outcome.is_steer
                            && outcome.retries <= MAX_STEER_INTERACTION_RETRIES
                            && is_steer_blocked_by_interaction(err) =>
                    {
                        let wait_for_main_end = outcome.retries >= MAX_STEER_INTERACTION_RETRIES;
                        debug!(
                            retries = outcome.retries,
                            wait_for_main_end,
                            "ACP 原生插话命中审批/提问竞态，待交互解除后自动补发"
                        );
                        report_steer(&state.events, outcome.prompt.delivery_id.as_ref(), true);
                        retry = Some(RetrySteer {
                            prompt: outcome.prompt,
                            seq_before: outcome.seq_before,
                            retries: outcome.retries.saturating_add(1),
                            wait_for_main_end,
                        });
                        if has_midturn_retry(&retry)
                            && state.permission_reply_seq.load(Ordering::Acquire) > outcome.seq_before
                        {
                            send_pending_steer(
                                state,
                                &live.rpc,
                                &live.session_id,
                                turn_gen,
                                false,
                                &mut retry,
                                &mut inflight,
                            )
                            .await?;
                        }
                    }
                    Err(failure) => {
                        let _ = live.rpc.drain_inbound_on_turn_end().await;
                        let mut steer = state.active_steer.lock().await;
                        if steer.as_ref().is_some_and(|h| h.turn_gen == turn_gen) {
                            steer.take();
                        }
                        drop(steer);
                        if !inflight.is_empty()
                            || !incoming.is_empty()
                            || steer_rx.try_recv().is_ok()
                        {
                            live.rpc.shutdown().await;
                        }
                        return Err(match failure {
                            RpcFailure::Remote(err) => AcpTurnError::RemoteRpc(err),
                            RpcFailure::Local(err) => AcpTurnError::Driver(err),
                        });
                    }
                }
            }
            maybe_rx = steer_rx.recv(), if !steer_closed => {
                match maybe_rx {
                    Some(rx) => {
                        incoming.spawn(async move { rx.await.ok().flatten() });
                    }
                    None => steer_closed = true,
                }
            }
            Some(joined) = incoming.join_next(), if !incoming.is_empty() => {
                if let Ok(Some(sub)) = joined {
                    spawn_prompt_waiter(
                        &mut inflight,
                        true,
                        sub.prompt,
                        sub.seq_before,
                        0,
                        sub.waiter,
                    );
                }
            }
            () = wait_midturn_retry_trigger(state, &retry), if midturn_retry => {
                send_pending_steer(
                    state,
                    &live.rpc,
                    &live.session_id,
                    turn_gen,
                    false,
                    &mut retry,
                    &mut inflight,
                )
                .await?;
            }
        }
    }

    if let Some(abnormal) = first_abnormal_reason {
        return Ok(abnormal);
    }
    if missing_reason {
        return Err(AcpTurnError::Driver(ProviderError::Process(
            "ACP session/prompt 响应缺少有效的 stopReason 字段".into(),
        )));
    }
    Ok("end_turn".to_owned())
}
