//! 同一 app-server 可能同时上报多个原生线程。正文、完成、审批都必须属于本连接的本轮。
use std::sync::{Arc, atomic::Ordering};

use super::error_map::{parse_error_notification, parse_turn_completed_classified};
use super::map::map_notification;
use super::tools::map_tool_completed_with_output;
use crate::session_kit::redacted_error;
use crate::traits::DriverEvent;
use mesh_protocol::ErrorCode;
use serde_json::Value;
use std::collections::VecDeque;

use super::conn::CodexState;
use crate::stdio::jsonrpc::JsonRpcClient;

pub(super) async fn owns(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    conn_gen: u64,
    method: &str,
    params: &Value,
) -> bool {
    if same_thread_conn_gen(state, rpc, params).await != Some(conn_gen) {
        return false;
    }
    // 空闲期的额度基线只按线程归属处理，不能让它结束或开启下一轮。
    if !state.flags.is_active() {
        return method == "thread/tokenUsage/updated";
    }
    let _start = state.start_gate.lock().await;
    if state.flags.current_for_conn(conn_gen).is_none() || state.flags.is_stopped() {
        return false;
    }
    let mut current = state.active_turn_id.lock().await;
    let Some(id) = native_id(method, params) else {
        // `mcpServer/elicitation/request` 可能省略 `turnId`，此时归属当前线程的活跃轮次。
        return method == "mcpServer/elicitation/request"
            && params.get("turnId").is_none_or(Value::is_null)
            && current.is_some();
    };
    // 手动压缩的启动回执没有 turn.id，只能从同线程的压缩开始/完成事件取得。
    if current.is_none()
        && state.compacting.load(Ordering::SeqCst)
        && (method == "turn/started"
            || method == "turn/completed"
            || (matches!(method, "item/started" | "item/completed")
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
    conn_gen: u64,
    method: &str,
    params: &Value,
) -> bool {
    if !owns(state, rpc, conn_gen, method, params).await {
        return false;
    }
    let is_collab = matches!(method, "item/started" | "item/completed")
        && params.pointer("/item/type").and_then(Value::as_str) == Some("collabAgentToolCall");
    !is_collab
}

async fn deliver(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    conn_gen: u64,
    method: String,
    params: Value,
    turn_gen: Option<u64>,
) {
    if !accept_parent_event(state, rpc, conn_gen, &method, &params).await {
        return;
    }
    if state.flags.current_for_conn(conn_gen) != turn_gen {
        return;
    }
    let Some(turn_gen) = turn_gen else {
        if !state.flags.is_active() && method == "thread/tokenUsage/updated" {
            state.usage_tracker.lock().await.observe_idle(&params);
        }
        return;
    };
    // 取消态仍须放行 tokenUsage/updated 以记录本轮消耗并推高基线，避免把中断轮消耗转嫁到下一轮。
    if state.flags.is_cancelled()
        && !matches!(
            method.as_str(),
            "turn/completed" | "thread/tokenUsage/updated"
        )
    {
        return;
    }
    if method == "thread/tokenUsage/updated" {
        state.usage_tracker.lock().await.observe_turn(&params);
    }
    if method == "turn/completed" {
        let (ok, interrupted, completed_err) = parse_turn_completed_classified(&params);
        let (prior_err, already_reset) = {
            let mut stream = state.turn_stream.lock().await;
            (stream.take_last_error(), stream.was_reset_emitted())
        };
        let cancelled = state.flags.is_cancelled() || interrupted;
        let has_reset_err = completed_err.as_ref().is_some_and(|c| c.reset_thread)
            || prior_err.as_ref().is_some_and(|c| c.reset_thread);
        // 只要命中坏线程错误或本轮中途已发 SessionReset，即使终态为 cancelled 也必须拆链防复用坏线程。
        let should_detach = already_reset || has_reset_err;
        let classified = match (completed_err, prior_err) {
            (Some(c), Some(p))
                if c.code == ErrorCode::TurnFailed && p.code != ErrorCode::TurnFailed =>
            {
                Some(p)
            }
            (Some(c), Some(p)) if !c.reset_thread && p.reset_thread => Some(p),
            (Some(c), _) => Some(c),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        };
        let ok = ok && classified.is_none();
        let reset_reason = (!already_reset && has_reset_err)
            .then(|| classified.as_ref().map(|c| c.detail.clone()))
            .flatten();
        let error = classified
            .filter(|_| !cancelled)
            .map(|c| redacted_error(c.code, &c.detail, &state.mcp_servers));
        let detached = if should_detach {
            state
                .detach_stale_for_reset(rpc, reset_reason)
                .await
                .map(|(detached, _)| detached)
        } else {
            None
        };
        state
            .finish_turn(turn_gen, ok && !cancelled, cancelled, error)
            .await;
        if let Some(detached) = detached {
            state
                .conn
                .shutdown_detached(detached, &state.events, &state.flags)
                .await;
        }
        return;
    }
    if method == "error"
        && let Some(classified) = parse_error_notification(&params)
    {
        let reset_detail = classified.reset_thread.then(|| classified.detail.clone());
        state.turn_stream.lock().await.record_error(classified);
        if let Some(detail) = reset_detail {
            state.clear_thread_and_emit_reset(detail).await;
        }
    }
    if matches!(method.as_str(), "item/started" | "item/completed")
        && params.pointer("/item/type").and_then(Value::as_str) == Some("contextCompaction")
    {
        if method == "item/completed" {
            let status = params
                .pointer("/item/status")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("completed");
            let err_val = params.pointer("/item/error");
            let has_error = err_val.is_some_and(super::tools::is_non_empty_error);
            let failed_status = matches!(status, "failed" | "declined" | "error");
            if !has_error && !failed_status && !matches!(status, "cancelled" | "interrupted") {
                let _ = state.events.send(DriverEvent::ContextCompacted);
            } else if has_error || failed_status {
                let classified = match err_val.filter(|v| super::tools::is_non_empty_error(v)) {
                    Some(e) => super::error_map::classify_codex_error(e),
                    None => super::error_map::ClassifiedCodexError {
                        code: ErrorCode::TurnFailed,
                        detail: format!("Codex 上下文压缩失败（status={status}）"),
                        reset_thread: false,
                    },
                };
                state.turn_stream.lock().await.record_error(classified);
            }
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
        let (events, allow_tool, buffered_output) = {
            let mut stream = state.turn_stream.lock().await;
            let events = stream.completion_events(&params);
            let allow_tool = stream.claim_tool_completion(&params);
            let output = allow_tool
                .then(|| stream.take_command_output(&params))
                .flatten();
            (events, allow_tool, output)
        };
        for event in events {
            let _ = state.events.send(event);
        }
        if allow_tool {
            for event in map_tool_completed_with_output(&params, buffered_output) {
                let _ = state.events.send(event);
            }
        }
        return;
    }
    for event in map_notification(&method, &params) {
        let _ = state.events.send(event);
    }
}

const MAX_EARLY_FRAMES: usize = 128;
const MAX_EARLY_BYTES: usize = 2 * 1024 * 1024;

enum EarlyFrame {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        rpc: Arc<JsonRpcClient>,
        id: Value,
        method: String,
        params: Value,
    },
}

fn estimate_json_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(_) => 16,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(items) => items.iter().fold(2usize, |acc, item| {
            acc.saturating_add(estimate_json_bytes(item) + 1)
        }),
        Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(k.len().saturating_add(4))
                .saturating_add(estimate_json_bytes(v))
        }),
    }
}

/// 仅在 turn/start 往返及重放期间存在。限制帧数与总字节，噪声过多时优先保留完成帧与反向请求。
#[derive(Default)]
pub(super) struct EarlyNotifications {
    frames: VecDeque<(EarlyFrame, usize)>,
    bytes: usize,
}

impl EarlyNotifications {
    fn is_terminal(frame: &EarlyFrame) -> bool {
        matches!(frame, EarlyFrame::Notification { method, .. } if method == "turn/completed")
    }

    /// 提取全部残留缓冲的反向请求（供开轮取消或收尾清空 `start_gate` 时逐一回错）。
    pub(super) fn into_requests(self) -> Vec<(Arc<JsonRpcClient>, Value)> {
        self.frames
            .into_iter()
            .filter_map(|(frame, _)| match frame {
                EarlyFrame::Request { rpc, id, .. } => Some((rpc, id)),
                EarlyFrame::Notification { .. } => None,
            })
            .collect()
    }

    /// 写入早期帧并返回因溢出被驱逐或直接拒收的反向请求 `id` 列表，由调用方锁外回发错误包避免远端挂死。
    fn push(&mut self, frame: EarlyFrame) -> Vec<Value> {
        let mut rejected_requests = Vec::new();
        let is_terminal = Self::is_terminal(&frame);
        let size = match &frame {
            EarlyFrame::Notification { method, params } => {
                method.len().saturating_add(estimate_json_bytes(params))
            }
            EarlyFrame::Request { method, params, .. } => method
                .len()
                .saturating_add(estimate_json_bytes(params))
                .saturating_add(32),
        };
        // 单帧超限且非终态时直接丢弃，避免清空已缓冲的正常前缀帧。
        if size > MAX_EARLY_BYTES && !is_terminal {
            if let EarlyFrame::Request { id, .. } = frame {
                rejected_requests.push(id);
            }
            return rejected_requests;
        }
        while self.frames.len() >= MAX_EARLY_FRAMES
            || self.bytes.saturating_add(size) > MAX_EARLY_BYTES
        {
            let pos = self
                .frames
                .iter()
                .position(|(f, _)| {
                    !Self::is_terminal(f) && matches!(f, EarlyFrame::Notification { .. })
                })
                .or_else(|| self.frames.iter().position(|(f, _)| !Self::is_terminal(f)));
            let Some(idx) = pos else {
                if !is_terminal {
                    if let EarlyFrame::Request { id, .. } = frame {
                        rejected_requests.push(id);
                    }
                    return rejected_requests;
                }
                break;
            };
            let Some((removed_frame, removed)) = self.frames.remove(idx) else {
                break;
            };
            if let EarlyFrame::Request { id, .. } = removed_frame {
                rejected_requests.push(id);
            }
            self.bytes = self.bytes.saturating_sub(removed);
        }
        if is_terminal && size > MAX_EARLY_BYTES {
            for (removed_frame, _) in self.frames.drain(..) {
                if let EarlyFrame::Request { id, .. } = removed_frame {
                    rejected_requests.push(id);
                }
            }
            self.bytes = 0;
        }
        self.bytes = self.bytes.saturating_add(size);
        self.frames.push_back((frame, size));
        rejected_requests
    }
}

async fn reply_evicted_requests(rpc: &JsonRpcClient, ids: Vec<Value>) {
    for id in ids {
        let _ = rpc
            .reply_error(id, -32603, "开轮缓冲溢出，已拒绝过载反向请求")
            .await;
    }
}

pub(super) async fn route_notification(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    method: String,
    params: Value,
) {
    // 账号级实时额度推送不绑定特定线程，直接刷新所属驱动实例的额度缓存。
    if method == "account/rateLimits/updated" {
        state.quota_cache.observe_rate_limits_updated(&params);
        return;
    }
    let Some(conn_gen) = same_thread_conn_gen(state, rpc, &params).await else {
        return;
    };
    if method == "thread/closed" {
        super::inbound::handle_thread_closed(state, rpc).await;
        return;
    }
    let turn_gen = state.flags.current_for_conn(conn_gen);
    {
        let mut gate = state.start_gate.lock().await;
        if turn_gen != state.flags.current_for_conn(conn_gen) {
            return;
        }
        if turn_gen.is_some()
            && let Some(early) = gate.as_mut()
        {
            let evicted = if native_id(&method, &params).is_some() {
                early.push(EarlyFrame::Notification { method, params })
            } else {
                Vec::new()
            };
            drop(gate);
            reply_evicted_requests(rpc, evicted).await;
            return;
        }
    }
    deliver(state, rpc, conn_gen, method, params, turn_gen).await;
}

pub(super) async fn route_request(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    id: Value,
    method: String,
    params: Value,
) {
    if let Some(conn_gen) = same_thread_conn_gen(state, rpc, &params).await {
        let turn_gen = state.flags.current_for_conn(conn_gen);
        {
            let mut gate = state.start_gate.lock().await;
            if turn_gen != state.flags.current_for_conn(conn_gen) {
                drop(gate);
                let _ = rpc.reply_error(id, -32602, "请求不属于当前会话轮次").await;
                return;
            }
            if turn_gen.is_some()
                && let Some(early) = gate.as_mut()
            {
                let evicted = early.push(EarlyFrame::Request {
                    rpc: Arc::clone(rpc),
                    id,
                    method,
                    params,
                });
                drop(gate);
                reply_evicted_requests(rpc, evicted).await;
                return;
            }
        }
        if owns(state, rpc, conn_gen, &method, &params).await
            && let Some(turn_gen) = turn_gen
        {
            super::inbound::handle_server_request(state, rpc, id, &method, &params, turn_gen).await;
            return;
        }
    }
    let _ = rpc.reply_error(id, -32602, "请求不属于当前会话轮次").await;
}

/// 重放期间新通知/请求仍进入队尾，防止新帧越过旧帧。锁内只取一帧，不执行回调或 I/O。
pub(super) async fn replay(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    conn_gen: u64,
    turn_gen: u64,
) {
    loop {
        let mut gate = state.start_gate.lock().await;
        if state.flags.current_for_conn(conn_gen) != Some(turn_gen) {
            return;
        }
        let Some(early) = gate.as_mut() else {
            return;
        };
        let Some((frame, size)) = early.frames.pop_front() else {
            *gate = None;
            return;
        };
        early.bytes = early.bytes.saturating_sub(size);
        drop(gate);
        match frame {
            EarlyFrame::Notification { method, params } => {
                deliver(state, rpc, conn_gen, method, params, Some(turn_gen)).await;
            }
            EarlyFrame::Request {
                rpc: req_rpc,
                id,
                method,
                params,
            } => {
                if owns(state, &req_rpc, conn_gen, &method, &params).await {
                    super::inbound::handle_server_request(
                        state, &req_rpc, id, &method, &params, turn_gen,
                    )
                    .await;
                } else {
                    let _ = req_rpc
                        .reply_error(id, -32602, "请求不属于当前会话轮次")
                        .await;
                }
            }
        }
    }
}

async fn same_thread_conn_gen(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    params: &Value,
) -> Option<u64> {
    let live = state.conn.get().await?;
    if !Arc::ptr_eq(&live.rpc, rpc)
        || params.get("threadId").and_then(Value::as_str) != Some(live.thread_id.as_str())
    {
        return None;
    }
    state.conn.generation_of(&live).await
}

fn native_id<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let nested = params.pointer("/turn/id").filter(|v| !v.is_null());
    let flat = params.get("turnId").filter(|v| !v.is_null());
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
