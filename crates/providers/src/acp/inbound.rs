//! ACP 入站消息泵：分派流式更新、权限审批、交互提问与连接关闭收尾。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::Value;

use crate::acp::conn::{AcpState, PendingApproval};
use crate::acp::elicitation::{
    ElicitationEnvelope, elicitation_cancel_response, is_interaction_permission,
};
use crate::acp::permission::{cancelled_outcome, parse_permission_request, permission_outcome};
use crate::acp::question_flow::{
    cancel_pending_questions, handle_elicitation, handle_interaction_question,
};
use crate::session_kit::{ConnClosed, PendingInsert, on_rpc_closed};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::BoundedRx;
use crate::traits::DriverEvent;

async fn owns_active_prompt(state: &AcpState, rpc: &Arc<JsonRpcClient>, params: &Value) -> bool {
    state.flags.is_active_uncancelled()
        && state
            .active_prompt
            .lock()
            .await
            .as_ref()
            .is_some_and(|p| p.owns(rpc, params))
}

pub(super) async fn pump_inbound(
    state: Arc<AcpState>,
    rpc: Arc<JsonRpcClient>,
    mut rx: BoundedRx<RpcInbound>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification {
                method,
                params,
                during_prompt: true,
            } if method == "session/update" => {
                if state.flags.is_active_uncancelled()
                    && let Some(prompt) = state.active_prompt.lock().await.as_mut()
                    && prompt.owns(&rpc, &params)
                {
                    prompt.update(&params).await;
                }
            }
            RpcInbound::Request { id, method, params }
                if method == "session/request_permission" =>
            {
                if owns_active_prompt(&state, &rpc, &params).await {
                    handle_permission(&state, &rpc, id, &params).await;
                } else {
                    let _ = rpc.reply_ok(id, cancelled_outcome()).await;
                }
            }
            RpcInbound::Request { id, method, params }
                if matches!(
                    method.as_str(),
                    "session/elicitation" | "_session/elicitation" | "elicitation/create"
                ) =>
            {
                let envelope = if method == "elicitation/create" {
                    ElicitationEnvelope::Flat
                } else {
                    ElicitationEnvelope::LegacyNested
                };
                if owns_active_prompt(&state, &rpc, &params).await {
                    handle_elicitation(&state, &rpc, id, &params, envelope).await;
                } else {
                    let _ = rpc
                        .reply_ok(id, elicitation_cancel_response(envelope))
                        .await;
                }
            }
            RpcInbound::Request { id, method, .. } => {
                let _ = rpc
                    .reply_error(id, -32601, &format!("客户端未实现方法: {method}"))
                    .await;
            }
            RpcInbound::Barrier(ack) => {
                let _ = ack.send(());
            }
            RpcInbound::Closed { stderr } => {
                let closed = ConnClosed {
                    driver: "ACP",
                    stderr: &stderr,
                    mcp_servers: &state.mcp_servers,
                    flags: &state.flags,
                    events: &state.events,
                };
                // ACP 回合由 `run_turn` 独占收尾（区分 `AgentConnection`），
                // 此处绝不代结 `turn_gen`，避免旧连接延迟关闭误杀下一轮 `ensure_ready` 中的新回合。
                on_rpc_closed(
                    &state.conn,
                    &rpc,
                    |cur| Arc::ptr_eq(&cur.rpc, &rpc),
                    closed,
                    |_, _, _| std::future::ready(()),
                    || async {
                        // 仅排空并取消仍归属退出连接 `rpc` 的审批与提问，防止误撤新连接请求。
                        state.cancel_pending_approvals(Some(&rpc)).await;
                        cancel_pending_questions(&state, Some(&rpc)).await;
                    },
                )
                .await;
                break;
            }
            RpcInbound::Notification { .. } => {}
        }
    }
    rpc.mark_inbound_drained();
}

pub(super) async fn handle_permission(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
) {
    if !state.flags.is_active_uncancelled() {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    }
    // agy 原生交互选择借道 session/request_permission，必须路由为同步提问而非审批卡。
    if is_interaction_permission(params) {
        handle_interaction_question(state, rpc, rpc_id, params).await;
        return;
    }
    let parsed = parse_permission_request(params);
    if *state.permission.lock().await == PermissionMode::Auto && parsed.allow_option_id.is_some() {
        if !state.flags.is_active_uncancelled() {
            let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            return;
        }
        if let Some((id, patch)) = parsed.preview
            && let Some(prompt) = state
                .active_prompt
                .lock()
                .await
                .as_mut()
                .filter(|p| p.owns(rpc, params))
        {
            prompt.approval_preview(id, Some(patch));
        }
        let outcome = permission_outcome(
            ApprovalDecision::Allow,
            parsed.allow_option_id.as_deref(),
            parsed.deny_option_id.as_deref(),
        );
        // 写入回包前先置位，避免轮次极速结束时与 reset_allow_always_conn 竞态漏检。
        if parsed.allow_is_always
            && let Some(live) = state.conn.get().await
            && Arc::ptr_eq(&live.rpc, rpc)
        {
            live.used_allow_always.store(true, Ordering::SeqCst);
        }
        {
            let _gate = state.permission_reply_gate.lock().await;
            let _ = rpc.reply_ok(rpc_id, outcome).await;
        }
        state.mark_interaction_replied();
        return;
    }
    let pending = PendingApproval {
        preview: parsed.preview,
        rpc: Arc::clone(rpc),
        rpc_id: rpc_id.clone(),
        allow_option_id: parsed.allow_option_id,
        allow_is_always: parsed.allow_is_always,
        deny_option_id: parsed.deny_option_id,
        turn_gen: state.flags.current(),
    };
    let approval_id = match state
        .approvals
        .insert_if_unique(
            || state.flags.is_active_uncancelled(),
            |existing| Arc::ptr_eq(&existing.rpc, rpc) && existing.rpc_id == rpc_id,
            pending,
        )
        .await
    {
        PendingInsert::Inserted(id) => id,
        PendingInsert::Duplicate => return,
        PendingInsert::Rejected => {
            let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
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
