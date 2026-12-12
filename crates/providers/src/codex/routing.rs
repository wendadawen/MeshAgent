//! 同一条 app-server 连接可能报告其他原生线程的事件；不得消费它们的结果或审批。
use super::conn::CodexState;
use crate::stdio::jsonrpc::JsonRpcClient;
use serde_json::Value;
use std::sync::Arc;

pub(super) async fn owns(state: &CodexState, rpc: &Arc<JsonRpcClient>, params: &Value) -> bool {
    let Some(live) = state.conn.lock().await.clone() else {
        return false;
    };
    if !Arc::ptr_eq(&live.rpc, rpc)
        || params.get("threadId").and_then(Value::as_str) != Some(live.thread_id.as_str())
    {
        return false;
    }
    if let Some(id) = params.get("turnId").or_else(|| params.pointer("/turn/id"))
        && let Some(expected) = state.active_turn_id.lock().await.as_deref()
    {
        return id.as_str() == Some(expected);
    }
    true
}
