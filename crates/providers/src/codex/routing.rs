//! 同一 app-server 可能同时上报多个原生线程。正文、完成、审批都必须属于本连接的本轮。
use std::sync::{Arc, atomic::Ordering};

use super::map::{map_notification, parse_turn_completed};
use crate::traits::DriverEvent;
use mesh_protocol::{ErrorCode, ErrorPayload};
use serde_json::Value;
use std::collections::VecDeque;

use super::conn::CodexState;
use crate::stdio::jsonrpc::JsonRpcClient;

pub(super) async fn owns(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: &str,
    params: &Value,
) -> bool {
    if !same_thread(state, rpc, params).await {
        return false;
    }
    // 空闲期的额度基线只按线程归属处理，不能让它结束或开启下一轮。
    if !state.flags.is_active() {
        return method == "thread/tokenUsage/updated";
    }
    let _start = state.start_gate.lock().await;
    if !state.flags.is_active() || state.flags.is_stopped() {
        return false;
    }
    let mut current = state.active_turn_id.lock().await;
    let Some(id) = native_id(method, params) else {
        return false;
    };
    // 手动压缩的启动回执没有 turn.id，只能从同线程的压缩开始事件取得。
    if current.is_none()
        && state.compacting.load(Ordering::SeqCst)
        && (method == "turn/started"
            || (method == "item/started"
                && params.pointer("/item/type").and_then(Value::as_str)
                    == Some("contextCompaction")))
    {
        *current = Some(id.to_owned());
    }
    current.as_deref() == Some(id)
}

/// 仅放行属于主线程且非原生子代理协作项的通知，确保子线程不会污染主会话流。
async fn accept_parent_event(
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

async fn deliver(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: String,
    params: Value,
    turn_gen: Option<u64>,
) {
    if !accept_parent_event(state, rpc, &method, &params).await {
        return;
    }
    if state.flags.current() != turn_gen {
        return;
    }
    let Some(turn_gen) = turn_gen else {
        if method == "thread/tokenUsage/updated" {
            state.usage_tracker.lock().await.observe_idle(&params);
        }
        return;
    };
    if method == "thread/tokenUsage/updated" {
        state.usage_tracker.lock().await.observe_turn(&params);
    }
    if method == "turn/completed" {
        let (ok, interrupted, err) = parse_turn_completed(&params);
        let cancelled = state.flags.is_cancelled() || interrupted;
        let error = err
            .filter(|_| !cancelled)
            .map(|detail| ErrorPayload::new(ErrorCode::TurnFailed, detail));
        state
            .finish_turn(turn_gen, ok && !cancelled, cancelled, error)
            .await;
        return;
    }
    if matches!(method.as_str(), "item/started" | "item/completed")
        && params.pointer("/item/type").and_then(Value::as_str) == Some("contextCompaction")
    {
        if method == "item/completed" {
            let _ = state.events.send(DriverEvent::ContextCompacted);
        }
        return;
    }
    let stream_events = state
        .turn_stream
        .lock()
        .await
        .handle_stream_notification(&method, &params);
    if let Some(events) = stream_events {
        for event in events {
            let _ = state.events.send(event);
        }
        return;
    }
    if method == "item/started" {
        let (rollbacks, allow_tool) = state.turn_stream.lock().await.on_item_started(&params);
        for event in rollbacks {
            let _ = state.events.send(event);
        }
        if allow_tool {
            for event in map_notification(&method, &params) {
                if matches!(event, DriverEvent::ToolStarted { .. }) {
                    rpc.observe_tool_start().await;
                }
                let _ = state.events.send(event);
            }
        }
        return;
    }
    if method == "item/completed" {
        let events = state.turn_stream.lock().await.completion_events(&params);
        for event in events {
            let _ = state.events.send(event);
        }
        for event in map_notification(&method, &params) {
            let _ = state.events.send(event);
        }
        return;
    }
    for event in map_notification(&method, &params) {
        let _ = state.events.send(event);
    }
}

/// 仅在 turn/start 往返及重放期间存在。限制帧数与总字节，噪声过多时优先保留完成帧。
#[derive(Default)]
pub(super) struct EarlyNotifications {
    frames: VecDeque<(String, Value, usize)>,
    bytes: usize,
}

impl EarlyNotifications {
    fn push(&mut self, method: String, params: Value) {
        let size = method.len() + params.to_string().len();
        while self.frames.len() >= 128 || self.bytes + size > 2 * 1024 * 1024 {
            let pos = self
                .frames
                .iter()
                .position(|(m, _, _)| m != "turn/completed");
            if pos.is_none() && method != "turn/completed" {
                return;
            }
            let Some((_, _, removed)) = self.frames.remove(pos.unwrap_or(0)) else {
                break;
            };
            self.bytes -= removed;
        }
        self.bytes += size;
        self.frames.push_back((method, params, size));
    }
}

pub(super) async fn route_notification(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: String,
    params: Value,
) {
    let turn_gen = state.flags.current();
    if !same_thread(state, rpc, &params).await {
        return;
    }
    {
        let mut gate = state.start_gate.lock().await;
        if turn_gen != state.flags.current() {
            return;
        }
        if let Some(early) = gate.as_mut() {
            if native_id(&method, &params).is_some() {
                early.push(method, params);
            }
            return;
        }
    }
    deliver(state, rpc, method, params, turn_gen).await;
}

/// 重放期间新通知仍进入队尾，防止新帧越过旧帧。锁内只取一帧，不执行回调或 I/O。
pub(super) async fn replay(state: &CodexState, rpc: &Arc<JsonRpcClient>, turn_gen: u64) {
    loop {
        let mut gate = state.start_gate.lock().await;
        if state.flags.current() != Some(turn_gen) {
            return;
        }
        let Some(early) = gate.as_mut() else {
            return;
        };
        let Some((method, params, size)) = early.frames.pop_front() else {
            *gate = None;
            return;
        };
        early.bytes -= size;
        drop(gate);
        deliver(state, rpc, method, params, Some(turn_gen)).await;
    }
}

async fn same_thread(state: &CodexState, rpc: &Arc<JsonRpcClient>, params: &Value) -> bool {
    state.conn.get().await.is_some_and(|live| {
        Arc::ptr_eq(&live.rpc, rpc)
            && params.get("threadId").and_then(Value::as_str) == Some(live.thread_id.as_str())
    })
}

fn native_id<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let nested = params.pointer("/turn/id");
    let flat = params.get("turnId");
    let native = match method {
        "turn/started" | "turn/completed" => nested,
        _ => flat,
    };
    let id = native.and_then(Value::as_str).filter(|id| !id.is_empty())?;
    if nested.is_some_and(|v| v != id) || flat.is_some_and(|v| v != id) {
        return None;
    }
    Some(id)
}
