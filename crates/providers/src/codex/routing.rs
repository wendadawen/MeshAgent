//! 同一 app-server 可能同时上报多个原生线程。正文、完成、审批都必须属于本连接的本轮。
use super::conn::CodexState;
use crate::stdio::jsonrpc::JsonRpcClient;
use serde_json::Value;
use std::sync::{Arc, atomic::Ordering};

pub(super) async fn owns(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: &str,
    params: &Value,
) -> bool {
    let Some(live) = state.conn.lock().await.clone() else {
        return false;
    };
    let legacy = matches!(method, "execCommandApproval" | "applyPatchApproval");
    let thread_key = if legacy { "conversationId" } else { "threadId" };
    if !Arc::ptr_eq(&live.rpc, rpc)
        || params.get(thread_key).and_then(Value::as_str) != Some(live.thread_id.as_str())
        || params.get("threadId").is_some_and(|v| v != &live.thread_id)
    {
        return false;
    }
    // 空闲期的额度基线只按线程归属处理，不能让它结束或开启下一轮。
    if !state.turn_active.load(Ordering::SeqCst) {
        return method == "thread/tokenUsage/updated";
    }
    let _start = state.start_gate.lock().await;
    if !state.turn_active.load(Ordering::SeqCst) || state.stopped.load(Ordering::SeqCst) {
        return false;
    }
    let mut current = state.active_turn_id.lock().await;
    if legacy {
        // 旧审批协议只有 conversationId，不把缺少线程的请求当成当前会话。
        return current.is_some()
            && params
                .get("turnId")
                .is_none_or(|v| v.as_str() == current.as_deref());
    }
    let nested = params.pointer("/turn/id");
    let flat = params.get("turnId");
    let native = match method {
        "turn/started" | "turn/completed" => nested,
        _ => flat,
    };
    let Some(id) = native.and_then(Value::as_str).filter(|id| !id.is_empty()) else {
        return false;
    };
    if nested.is_some_and(|v| v != id) || flat.is_some_and(|v| v != id) {
        return false;
    }
    // 手动压缩的启动回执没有 turn.id，只能从同线程的压缩开始事件取得。
    if current.is_none() && state.compacting.load(Ordering::SeqCst) {
        if method == "thread/compacted" {
            return true;
        }
        if method == "turn/started"
            || (method == "item/started"
                && params.pointer("/item/type").and_then(Value::as_str)
                    == Some("contextCompaction"))
        {
            *current = Some(id.to_owned());
        }
    }
    current.as_deref() == Some(id)
}

/// 仅放行属于主线程且非原生子代理协作项的通知，确保子线程不会污染主会话流。
pub(super) async fn accept_parent_event(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: &str,
    params: &Value,
) -> bool {
    if !owns(state, rpc, method, params).await {
        return false;
    }
    let is_collab = matches!(method, "item/started" | "item/completed")
        && params.pointer("/item/type").and_then(Value::as_str) == Some("collabAgentToolCall");
    !is_collab
}
