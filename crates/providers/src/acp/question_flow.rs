//! ACP 同步提问反向 RPC 生命周期（`session/elicitation` 与 `interaction_*` 挂起、回包与取消）。

use std::sync::Arc;

use mesh_protocol::QuestionItem;
use serde_json::Value;

use crate::acp::conn::AcpState;
use crate::acp::elicitation::{
    ElicitationEnvelope, ParsedElicitation, elicitation_cancel_response,
    encode_interaction_outcome, parse_elicitation_request, parse_interaction_question,
};
use crate::acp::permission::cancelled_outcome;
use crate::session_kit::PendingInsert;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::traits::{DriverEvent, ProviderError};

/// 待用户回答的同步 ACP 提问。
pub(super) enum PendingQuestion {
    Elicitation {
        rpc: Arc<JsonRpcClient>,
        rpc_id: Value,
        parsed: ParsedElicitation,
        turn_gen: Option<u64>,
    },
    Interaction {
        rpc: Arc<JsonRpcClient>,
        rpc_id: Value,
        options: Vec<(String, String)>,
        turn_gen: Option<u64>,
    },
}

async fn enqueue_question(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    prepared: Option<(Vec<QuestionItem>, PendingQuestion)>,
    cancel_reply: Value,
) {
    let Some((items, pending)) = prepared else {
        let _ = rpc.reply_ok(rpc_id, cancel_reply).await;
        return;
    };
    let question_id = match state
        .questions
        .insert_if_unique(
            || state.flags.is_active_uncancelled(),
            |existing| Arc::ptr_eq(existing.rpc(), rpc) && existing.rpc_id() == &rpc_id,
            pending,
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
    let _ = state.events.send(DriverEvent::QuestionRequested {
        question_id,
        items,
        deferred: false,
    });
}

/// 处理 `session/elicitation` / `_session/elicitation` / `elicitation/create` 反向请求。
pub(super) async fn handle_elicitation(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
    envelope: ElicitationEnvelope,
) {
    let turn_gen = state.flags.current();
    let prepared = state
        .flags
        .is_active_uncancelled()
        .then(|| parse_elicitation_request(params, envelope))
        .flatten()
        .map(|parsed| {
            let items = parsed.items.clone();
            let pending = PendingQuestion::Elicitation {
                rpc: Arc::clone(rpc),
                rpc_id: rpc_id.clone(),
                parsed,
                turn_gen,
            };
            (items, pending)
        });
    enqueue_question(
        state,
        rpc,
        rpc_id,
        prepared,
        elicitation_cancel_response(envelope),
    )
    .await;
}

/// 处理 `interaction_*` 形态的 `session/request_permission`，路由为同步提问而非审批卡。
pub(super) async fn handle_interaction_question(
    state: &AcpState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    params: &Value,
) {
    let turn_gen = state.flags.current();
    let prepared = state
        .flags
        .is_active_uncancelled()
        .then(|| parse_interaction_question(params))
        .flatten()
        .map(|parsed| {
            let pending = PendingQuestion::Interaction {
                rpc: Arc::clone(rpc),
                rpc_id: rpc_id.clone(),
                options: parsed.options,
                turn_gen,
            };
            (parsed.items, pending)
        });
    enqueue_question(state, rpc, rpc_id, prepared, cancelled_outcome()).await;
}

/// 将用户回答回传给挂起的同步 ACP 提问；若轮次已打断/结束则回发取消态并报错。
pub(super) async fn respond_pending_question(
    state: &AcpState,
    question_id: &str,
    answer: &str,
) -> Result<(), ProviderError> {
    let _gate = state.permission_reply_gate.lock().await;
    let pending = state
        .questions
        .take(question_id, "未找到待回答的提问")
        .await?;
    let still_active = state.flags.is_active_uncancelled()
        && pending.turn_gen().is_none_or(|g| state.flags.running(g));
    if !still_active {
        match pending {
            PendingQuestion::Elicitation {
                rpc,
                rpc_id,
                parsed,
                ..
            } => {
                let _ = rpc
                    .reply_ok(rpc_id, elicitation_cancel_response(parsed.envelope))
                    .await;
            }
            PendingQuestion::Interaction { rpc, rpc_id, .. } => {
                let _ = rpc.reply_ok(rpc_id, cancelled_outcome()).await;
            }
        }
        return Err(ProviderError::Process(
            "当前轮次已打断或结束，已取消提问回答".into(),
        ));
    }
    let res = match pending {
        PendingQuestion::Elicitation {
            rpc,
            rpc_id,
            parsed,
            ..
        } => {
            let reply = parsed.encode_response(answer);
            rpc.reply_ok(rpc_id, reply).await
        }
        PendingQuestion::Interaction {
            rpc,
            rpc_id,
            options,
            ..
        } => {
            let reply = encode_interaction_outcome(&options, answer);
            rpc.reply_ok(rpc_id, reply).await
        }
    };
    if res.is_ok() {
        state.mark_interaction_replied();
    }
    res
}

impl PendingQuestion {
    fn rpc(&self) -> &Arc<JsonRpcClient> {
        match self {
            Self::Elicitation { rpc, .. } | Self::Interaction { rpc, .. } => rpc,
        }
    }

    fn rpc_id(&self) -> &Value {
        match self {
            Self::Elicitation { rpc_id, .. } | Self::Interaction { rpc_id, .. } => rpc_id,
        }
    }

    fn turn_gen(&self) -> Option<u64> {
        match self {
            Self::Elicitation { turn_gen, .. } | Self::Interaction { turn_gen, .. } => *turn_gen,
        }
    }
}

/// 取消挂起的同步提问；`rpc` 为 `Some` 时仅取消归属该连接的提问，为 `None` 时全量取消。
pub(super) async fn cancel_pending_questions(state: &AcpState, rpc: Option<&Arc<JsonRpcClient>>) {
    let items = state
        .questions
        .drain_matching(rpc, |item, target| Arc::ptr_eq(item.rpc(), target))
        .await;
    reply_cancelled_questions(items).await;
}

/// 仅取消归属指定 `turn_gen` 的挂起同步提问，防延迟中断误撤新轮提问。
pub(super) async fn cancel_pending_questions_for_turn(state: &AcpState, turn_gen: u64) {
    let items = state
        .questions
        .drain_if(|item| item.turn_gen() == Some(turn_gen))
        .await;
    reply_cancelled_questions(items).await;
}

async fn reply_cancelled_questions(items: Vec<PendingQuestion>) {
    for pending in items {
        match pending {
            PendingQuestion::Elicitation {
                rpc,
                rpc_id,
                parsed,
                ..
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
