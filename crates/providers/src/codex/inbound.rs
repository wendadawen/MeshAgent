//! Codex 入站消息泵、`thread/closed` 自愈与反向审批/提问请求分派。

use std::sync::Arc;

use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::warn;

use crate::codex::conn::{CodexState, PendingApproval, PendingQuestion};
use crate::codex::elicitation::{
    CodexApprovalKind, mcp_elicitation_cancel_reply, parse_mcp_elicitation_request,
    parse_permissions_request, reply_for_cancel, reply_for_decision,
};
use crate::codex::map::{ParsedCodexApproval, parse_approval_request, parse_user_question};
use crate::session_kit::{ConnClosed, PendingInsert, on_conn_closed};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::traits::DriverEvent;

/// 收到 `thread/closed` 通知时先在 `ready_gate` 下摘槽并原子捕获归属该 `rpc` 的轮号，再清 `external_id` / 收口轮次 / 关停旧连接。
pub(super) async fn handle_thread_closed(state: &CodexState, rpc: &Arc<JsonRpcClient>) {
    let reason = "Codex 线程已被服务端关闭，已重置以便下轮重建".to_string();
    let Some((detached, bound_turn)) = state.detach_stale_for_reset(rpc, Some(reason)).await else {
        return;
    };
    if let Some(turn_gen) = bound_turn {
        let err = ErrorPayload::new(
            ErrorCode::AgentConnection,
            "Codex 线程已关闭，本轮已结束，请重新发送消息",
        );
        state
            .finish_turn_for_conn(turn_gen, rpc, false, false, Some(err))
            .await;
    } else {
        let _gate = state.start_gate.lock().await;
        if !state.flags.is_active() {
            state.usage_tracker.lock().await.reset_thread();
            state.turn_stream.lock().await.reset();
        }
        let pending = state.take_pending(Some(rpc)).await;
        drop(_gate);
        CodexState::reply_cancelled(pending).await;
    }
    state
        .conn
        .shutdown_detached(detached, &state.events, &state.flags)
        .await;
}

pub(super) async fn pump_inbound(
    state: Arc<CodexState>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } => {
                super::routing::route_notification(&state, &rpc, method, params).await;
            }
            RpcInbound::Request { id, method, params } => {
                super::routing::route_request(&state, &rpc, id, method, params).await;
            }
            RpcInbound::Barrier(ack) => {
                let _ = ack.send(());
            }
            RpcInbound::Closed { stderr } => {
                let closed = ConnClosed {
                    driver: "Codex",
                    stderr: &stderr,
                    mcp_servers: &state.mcp_servers,
                    flags: &state.flags,
                    events: &state.events,
                };
                let owned = on_conn_closed(
                    &state.conn,
                    |cur| Arc::ptr_eq(&cur.rpc, &rpc),
                    closed,
                    |turn_gen, interrupted, error| {
                        state.finish_turn_for_conn(turn_gen, &rpc, false, interrupted, error)
                    },
                )
                .await;
                if owned {
                    state.live_pid.store(0, std::sync::atomic::Ordering::SeqCst);
                }
                let pending = state.take_pending(Some(&rpc)).await;
                CodexState::reply_cancelled(pending).await;
                if !owned {
                    rpc.shutdown().await;
                }
                break;
            }
        }
    }
    rpc.mark_inbound_drained();
}

pub(super) async fn handle_server_request(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    method: &str,
    params: &Value,
    turn_gen: u64,
) {
    let active = || state.flags.running(turn_gen);
    if method == "item/tool/requestUserInput"
        && let Some(q) = parse_user_question(params)
    {
        let question_id = match state
            .questions
            .insert_if_unique(
                active,
                |existing| Arc::ptr_eq(&existing.rpc, rpc) && existing.rpc_id == rpc_id,
                PendingQuestion {
                    rpc: Arc::clone(rpc),
                    rpc_id: rpc_id.clone(),
                    question_keys: q.keys,
                },
            )
            .await
        {
            PendingInsert::Inserted(id) => id,
            PendingInsert::Duplicate => return,
            PendingInsert::Rejected => {
                let _ = rpc.reply_ok(rpc_id, json!({"answers": {}})).await;
                return;
            }
        };
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            items: q.items,
            deferred: false,
        });
        return;
    }
    if method == "mcpServer/elicitation/request" {
        let (parsed, accept_reply) = parse_mcp_elicitation_request(params);
        let Some(accept_reply) = accept_reply else {
            warn!("Codex MCP Elicitation 无法自动交互，返回 cancel");
            let _ = rpc.reply_ok(rpc_id, mcp_elicitation_cancel_reply()).await;
            return;
        };
        let kind = CodexApprovalKind::McpElicitation { accept_reply };
        dispatch_approval(state, rpc, rpc_id, parsed, kind, active).await;
        return;
    }
    if method == "item/permissions/requestApproval" {
        let (parsed, requested) = parse_permissions_request(params);
        let kind = CodexApprovalKind::Permissions { requested };
        dispatch_approval(state, rpc, rpc_id, parsed, kind, active).await;
        return;
    }
    let Some(parsed) = parse_approval_request(method, params) else {
        let _ = rpc
            .reply_error(rpc_id, -32601, &format!("客户端未实现方法: {method}"))
            .await;
        return;
    };
    dispatch_approval(
        state,
        rpc,
        rpc_id,
        parsed,
        CodexApprovalKind::Standard,
        active,
    )
    .await;
}

async fn dispatch_approval(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    parsed: ParsedCodexApproval,
    kind: CodexApprovalKind,
    active: impl FnOnce() -> bool,
) {
    if *state.permission.lock().await == PermissionMode::Auto {
        let reply = if active() {
            reply_for_decision(&kind, ApprovalDecision::Allow)
        } else {
            reply_for_cancel(&kind)
        };
        let _ = rpc.reply_ok(rpc_id, reply).await;
        return;
    }
    let cancel_reply = reply_for_cancel(&kind);
    let approval_id = match state
        .approvals
        .insert_if_unique(
            active,
            |existing| Arc::ptr_eq(&existing.rpc, rpc) && existing.rpc_id == rpc_id,
            PendingApproval {
                rpc: Arc::clone(rpc),
                rpc_id: rpc_id.clone(),
                kind,
            },
        )
        .await
    {
        PendingInsert::Inserted(id) => id,
        PendingInsert::Duplicate => return,
        PendingInsert::Rejected => {
            let _ = rpc.reply_ok(rpc_id, cancel_reply).await;
            return;
        }
    };
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}
