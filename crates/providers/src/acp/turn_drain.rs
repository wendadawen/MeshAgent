//! ACP 轮次用量累加、插话并发跟踪、审批/提问竞态重试与取消宽限期排空辅助。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::TurnUsage;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::acp::conn::{AcpState, SteerSubmission};
use crate::acp::map::parse_prompt_usage;
use crate::acp::turn_runner::CANCEL_NOTIFY_TIMEOUT;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcFailure, RpcResponseWaiter};
use crate::traits::ProviderError;

/// 轮内因审批/提问毫秒级竞态被拒收的插话，在主轮仍在运行时最多尝试即时重发次数；
/// 超出上限后暂存至主轮 `end_turn` 完成后再补发，确保不丢失也不误杀主轮。
pub(super) const MAX_STEER_INTERACTION_RETRIES: u8 = 3;
const STEER_RETRY_FALLBACK_POLL: Duration = Duration::from_millis(250);

pub(super) type SteerRx = mpsc::UnboundedReceiver<oneshot::Receiver<Option<SteerSubmission>>>;

pub(super) struct PromptOutcome {
    pub is_steer: bool,
    pub blocks: Value,
    pub seq_before: u64,
    pub retries: u8,
    pub res: Result<Value, RpcFailure>,
}

pub(super) struct RetrySteer {
    pub blocks: Value,
    pub seq_before: u64,
    pub retries: u8,
    pub wait_for_main_end: bool,
}

/// 识别 ACP CLI 因「当前运行中的 prompt 正在等待权限审批或提问回答」而明确拒收原生插话的远端错误。
pub(super) fn is_steer_blocked_by_interaction(err: &ProviderError) -> bool {
    let ProviderError::Process(detail) = err else {
        return false;
    };
    let lower = detail.to_ascii_lowercase();
    lower.contains("waiting for a permission or question answer")
        && (lower.contains("can't add this prompt") || lower.contains("cannot add this prompt"))
}

pub(super) fn spawn_prompt_waiter(
    inflight: &mut JoinSet<PromptOutcome>,
    is_steer: bool,
    blocks: Value,
    seq_before: u64,
    retries: u8,
    waiter: RpcResponseWaiter,
) {
    inflight.spawn(async move {
        let res = waiter.wait().await;
        PromptOutcome {
            is_steer,
            blocks,
            seq_before,
            retries,
            res,
        }
    });
}

pub(super) fn has_midturn_retry(queue: &Option<RetrySteer>) -> bool {
    queue.as_ref().is_some_and(|item| !item.wait_for_main_end)
}

/// 等待挂起审批/提问回包推进序号；若未收到对端交互请求（例如 CLI 内部审批），按有界退避兜底唤醒。
pub(super) async fn wait_midturn_retry_trigger(state: &AcpState, queue: &Option<RetrySteer>) {
    let min_seq = queue
        .as_ref()
        .filter(|item| !item.wait_for_main_end)
        .map(|item| item.seq_before);
    let Some(min_seq) = min_seq else {
        std::future::pending::<()>().await;
        return;
    };
    let notified = state.permission_settled.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let no_pending = state.approvals.is_empty().await && state.questions.is_empty().await;
    if no_pending && state.permission_reply_seq.load(Ordering::Acquire) > min_seq {
        return;
    }
    if no_pending {
        let _ = tokio::time::timeout(STEER_RETRY_FALLBACK_POLL, notified).await;
    } else {
        notified.await;
    }
}

/// 前一条插话完成后才取出下一条，避免新输入绕过明确被拒收的前项。
pub(super) async fn following_steer(state: &AcpState) -> Option<RetrySteer> {
    let mut guard = state.active_steer.lock().await;
    let handle = guard.as_mut()?;
    let Some(blocks) = handle.following.as_mut()?.pop_front() else {
        handle.following = None;
        return None;
    };
    Some(RetrySteer {
        blocks,
        seq_before: state.permission_reply_seq.load(Ordering::Acquire),
        retries: 0,
        wait_for_main_end: false,
    })
}

/// 发送队首插话或其重试。
pub(super) async fn send_pending_steer(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    session_id: &str,
    turn_gen: u64,
    allow_deferred: bool,
    pending: &mut Option<RetrySteer>,
    inflight: &mut JoinSet<PromptOutcome>,
) -> Result<(), ProviderError> {
    if !state.flags.running(turn_gen) {
        *pending = None;
        return Ok(());
    }
    if !allow_deferred && (!state.approvals.is_empty().await || !state.questions.is_empty().await) {
        return Ok(());
    }
    drop(state.permission_reply_gate.lock().await);
    if !allow_deferred && (!state.approvals.is_empty().await || !state.questions.is_empty().await) {
        return Ok(());
    }
    if let Some(item) = pending.take() {
        if item.wait_for_main_end && !allow_deferred {
            *pending = Some(item);
            return Ok(());
        }
        if !state.flags.running(turn_gen) {
            *pending = None;
            return Ok(());
        }
        let seq_before = state.permission_reply_seq.load(Ordering::Acquire);
        let waiter = rpc
            .start_call(
                "session/prompt",
                json!({ "sessionId": session_id, "prompt": item.blocks }),
            )
            .await?;
        if !state.flags.running(turn_gen) {
            if state.flags.is_stopped() {
                rpc.shutdown().await;
            } else if !rpc.is_closed() {
                let _ = tokio::time::timeout(
                    CANCEL_NOTIFY_TIMEOUT,
                    rpc.notify("session/cancel", json!({ "sessionId": session_id })),
                )
                .await;
            }
        }
        let retries = if allow_deferred {
            MAX_STEER_INTERACTION_RETRIES + 1
        } else {
            item.retries
        };
        spawn_prompt_waiter(inflight, true, item.blocks, seq_before, retries, waiter);
    }
    Ok(())
}

pub(super) fn merge_turn_usage(acc: &mut Option<TurnUsage>, next: Option<TurnUsage>) {
    let Some(next) = next else {
        return;
    };
    match acc {
        Some(total) => {
            total.input_tokens = total.input_tokens.saturating_add(next.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(next.output_tokens);
            total.total_tokens = total.total_tokens.saturating_add(next.total_tokens);
            total.cache_read_tokens = total
                .cache_read_tokens
                .saturating_add(next.cache_read_tokens);
            total.cache_creation_tokens = total
                .cache_creation_tokens
                .saturating_add(next.cache_creation_tokens);
            if let Some(more) = next.inferences {
                let list = total.inferences.get_or_insert_with(Vec::new);
                let remain = 64usize.saturating_sub(list.len());
                list.extend(more.into_iter().take(remain));
            }
        }
        None => *acc = Some(next),
    }
}

/// 取消态统一摘除插话句柄并清空未重发队列，在宽限期内回收全部已派发 `session/prompt`。
pub(super) async fn cancel_and_drain(
    state: &AcpState,
    rpc: &JsonRpcClient,
    cancel_grace: Duration,
    incoming: &mut JoinSet<Option<SteerSubmission>>,
    inflight: &mut JoinSet<PromptOutcome>,
    steer_rx: &mut SteerRx,
    total_usage: &mut Option<TurnUsage>,
) {
    state.active_steer.lock().await.take();
    while let Ok(rx) = steer_rx.try_recv() {
        incoming.spawn(async move { rx.await.ok().flatten() });
    }
    let deadline = tokio::time::Instant::now() + cancel_grace;
    while !incoming.is_empty() {
        let Ok(joined) = tokio::time::timeout_at(deadline, incoming.join_next()).await else {
            rpc.shutdown().await;
            return;
        };
        if let Some(Ok(Some(sub))) = joined {
            spawn_prompt_waiter(inflight, true, sub.blocks, sub.seq_before, 0, sub.waiter);
        }
    }
    while !inflight.is_empty() {
        let Ok(joined) = tokio::time::timeout_at(deadline, inflight.join_next()).await else {
            rpc.shutdown().await;
            return;
        };
        if let Some(Ok(PromptOutcome { res: Ok(val), .. })) = joined {
            merge_turn_usage(total_usage, parse_prompt_usage(&val));
        }
    }
    let _ = rpc.drain_inbound_on_turn_end().await;
}
