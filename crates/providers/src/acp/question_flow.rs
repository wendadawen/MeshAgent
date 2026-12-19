//! ACP 同步提问反向 RPC 生命周期（`session/elicitation` 与 `interaction_*` 挂起、回包与取消）。

use std::sync::Arc;

use serde_json::Value;

use crate::acp::conn::AcpState;
use crate::acp::elicitation::{
    ElicitationEnvelope, ParsedElicitation, elicitation_cancel_response,
    encode_interaction_outcome, parse_elicitation_request, parse_interaction_question,
};
use crate::acp::map::cancelled_outcome;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::{DriverEvent, ProviderError};

/// 待用户回答的同步 ACP 提问。
pub(super) enum PendingQuestion {
    Elicitation {
        rpc: Arc<JsonRpcClient>,
        rpc_id: Value,
        parsed: ParsedElicitation,
    },
    Interaction {
        rpc: Arc<JsonRpcClient>,
        rpc_id: Value,
        options: Vec<(String, String)>,
    },
}

/// 处理 `session/elicitation` / `_session/elicitation` / `elicitation/create` 反向请求。
pub(super) async fn handle_elicitation(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
    envelope: ElicitationEnvelope,
) {
    if !state.flags.is_active_uncancelled() {
        let _ = rpc
            .reply_ok(rpc_id, elicitation_cancel_response(envelope))
            .await;
        return;
    }
    let Some(parsed) = parse_elicitation_request(params, envelope) else {
        let _ = rpc
            .reply_ok(rpc_id, elicitation_cancel_response(envelope))
            .await;
        return;
    };
    let items = parsed.items.clone();
    let pending = PendingQuestion::Elicitation {
        rpc: Arc::clone(rpc),
        rpc_id: rpc_id.clone(),
        parsed,
    };
    let Some(question_id) = state
        .questions
        .insert_if(|| state.flags.is_active_uncancelled(), pending)
        .await
    else {
        let _ = rpc
            .reply_ok(rpc_id, elicitation_cancel_response(envelope))
            .await;
        return;
    };
    let _ = state.events.send(DriverEvent::QuestionRequested {
        question_id,
        items,
        deferred: false,
    });
}

/// 处理 `interaction_*` 形态的 `session/request_permission`，路由为同步提问而非审批卡。
pub(super) async fn handle_interaction_question(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
) {
    if !state.flags.is_active_uncancelled() {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    }
    let Some(parsed) = parse_interaction_question(params) else {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    };
    let items = parsed.items;
    let pending = PendingQuestion::Interaction {
        rpc: Arc::clone(rpc),
        rpc_id: rpc_id.clone(),
        options: parsed.options,
    };
    let Some(question_id) = state
        .questions
        .insert_if(|| state.flags.is_active_uncancelled(), pending)
        .await
    else {
        let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
        return;
    };
    let _ = state.events.send(DriverEvent::QuestionRequested {
        question_id,
        items,
        deferred: false,
    });
}

/// 将用户回答回传给挂起的同步 ACP 提问。
pub(super) async fn respond_pending_question(
    state: &AcpState,
    question_id: &str,
    answer: &str,
) -> Result<(), ProviderError> {
    let pending = state
        .questions
        .take(question_id, "未找到待回答的提问")
        .await?;
    match pending {
        PendingQuestion::Elicitation {
            rpc,
            rpc_id,
            parsed,
        } => {
            let reply = parsed.encode_response(answer);
            rpc.reply_ok(rpc_id, reply).await
        }
        PendingQuestion::Interaction {
            rpc,
            rpc_id,
            options,
        } => {
            let reply = encode_interaction_outcome(&options, answer);
            rpc.reply_ok(rpc_id, reply).await
        }
    }
}

impl PendingQuestion {
    fn rpc(&self) -> &Arc<JsonRpcClient> {
        match self {
            Self::Elicitation { rpc, .. } | Self::Interaction { rpc, .. } => rpc,
        }
    }
}

/// 取消所有挂起的同步提问，防止打断/断连/收尾时服务端永久挂起。
pub(super) async fn cancel_pending_questions(state: &AcpState) {
    cancel_questions(state.questions.drain().await).await;
}

/// 仅取消归属指定 `rpc` 连接的挂起同步提问，避免旧连接关闭误撤新连接提问。
pub(super) async fn cancel_pending_questions_for(state: &AcpState, rpc: &Arc<JsonRpcClient>) {
    let items = state
        .questions
        .drain_if(|item| Arc::ptr_eq(item.rpc(), rpc))
        .await;
    cancel_questions(items).await;
}

async fn cancel_questions(items: Vec<PendingQuestion>) {
    for pending in items {
        match pending {
            PendingQuestion::Elicitation {
                rpc,
                rpc_id,
                parsed,
            } => {
                let _ = rpc
                    .reply_ok(rpc_id, elicitation_cancel_response(parsed.envelope))
                    .await;
            }
            PendingQuestion::Interaction { rpc, rpc_id, .. } => {
                let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            }
        }
    }
}
