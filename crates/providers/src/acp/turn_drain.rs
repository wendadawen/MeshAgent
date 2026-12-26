//! ACP 轮次用量累加、插话等待与取消宽限期排空辅助。

use std::time::Duration;

use mesh_protocol::TurnUsage;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::acp::conn::AcpState;
use crate::acp::map::parse_prompt_usage;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcResponseWaiter};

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

pub(super) enum SteerNext {
    Waiter(RpcResponseWaiter),
    None,
    Cancelled,
}

pub(super) type SteerRx = mpsc::UnboundedReceiver<oneshot::Receiver<Option<RpcResponseWaiter>>>;

pub(super) async fn next_steered_waiter(
    state: &AcpState,
    rpc: &JsonRpcClient,
    turn_gen: u64,
    cancel_grace: Duration,
    steer_rx: &mut SteerRx,
    total_usage: &mut Option<TurnUsage>,
) -> SteerNext {
    loop {
        let pending_rx = {
            let mut guard = state.active_steer.lock().await;
            steer_rx.try_recv().ok().or_else(|| {
                *guard = None;
                None
            })
        };
        let Some(mut rx) = pending_rx else {
            return SteerNext::None;
        };
        tokio::select! {
            res = &mut rx => {
                if let Ok(Some(waiter)) = res {
                    return SteerNext::Waiter(waiter);
                }
            }
            _ = state.flags.wait_cancelled(turn_gen) => {
                let first = async {
                    match rx.await.ok().flatten() {
                        Some(w) => w.wait().await.ok(),
                        None => None,
                    }
                };
                cancel_and_drain(state, rpc, cancel_grace, first, steer_rx, total_usage).await;
                return SteerNext::Cancelled;
            }
        }
    }
}

/// 取消态统一摘除插话句柄，并在宽限期内回收当前与全部已派发的 `session/prompt`。
pub(super) async fn cancel_and_drain(
    state: &AcpState,
    rpc: &JsonRpcClient,
    cancel_grace: Duration,
    first_wait: impl std::future::Future<Output = Option<Value>>,
    steer_rx: &mut SteerRx,
    total_usage: &mut Option<TurnUsage>,
) {
    state.active_steer.lock().await.take();
    let deadline = tokio::time::Instant::now() + cancel_grace;
    let Ok(first_val) = tokio::time::timeout_at(deadline, first_wait).await else {
        rpc.clear_turn_fence();
        rpc.shutdown().await;
        return;
    };
    rpc.clear_turn_fence();
    if let Some(val) = first_val {
        merge_turn_usage(total_usage, parse_prompt_usage(&val));
    }
    while let Ok(ready_rx) = steer_rx.try_recv() {
        let Ok(ready) = tokio::time::timeout_at(deadline, ready_rx).await else {
            rpc.shutdown().await;
            return;
        };
        let Some(waiter) = ready.ok().flatten() else {
            continue;
        };
        let Ok(res) = tokio::time::timeout_at(deadline, waiter.wait()).await else {
            rpc.shutdown().await;
            return;
        };
        if let Ok(val) = res {
            merge_turn_usage(total_usage, parse_prompt_usage(&val));
        }
    }
    let _ = rpc.drain_inbound_on_turn_end().await;
}
