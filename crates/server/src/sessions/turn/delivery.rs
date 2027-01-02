//! 组装驱动输入并在收到原生回执后确认交接和答题。
use super::PendingTurn;
use super::queue::resolve_deferred_question;
use crate::sessions::{continuity, engine::Engine, handoff, live::LiveSession};
use mesh_providers::{DriverSession, ProviderError, TurnInput};
use std::sync::Arc;

/// 只给切换或重建过的原生会话补题干，时间线仍记录用户原文。
pub(super) fn question_context(
    state: &crate::sessions::live::LiveState,
    id: &str,
    reset: bool,
) -> Option<String> {
    if !reset && state.session.agent_models.is_empty() {
        return None;
    }
    let q = state.pending_questions.iter().find(|q| q.id == id)?;
    let mut context = String::from("[正在回答的问题]");
    for item in &q.items {
        context.push_str(&format!("\n{}", item.prompt));
        for (idx, opt) in item.options.iter().enumerate() {
            context.push_str(&format!("\n{}. {}", idx + 1, opt.label));
        }
    }
    Some(crate::util::truncate_chars(&context, 4096))
}

/// 送交驱动前为落盘了 `UserMessage` 的轮次补入跨 Agent 交接与断流续接上下文；
/// 跨 Agent 交接游标等收到原生回执后再推进。
pub(super) async fn deliver(
    engine: &Engine,
    live: &LiveSession,
    driver: Option<Arc<dyn DriverSession>>,
    turn: PendingTurn,
) -> Result<(), ProviderError> {
    let Some(driver) = driver else {
        return Err(ProviderError::Process("会话驱动未就绪".into()));
    };
    let PendingTurn {
        kind,
        user_msg_seq,
        turn_started_seq,
        turn_id,
        answering_question_id,
        input,
        actor,
        ..
    } = turn;
    let raw_text = answering_question_id.as_ref().map(|_| input.text.clone());
    let anchor_seq = user_msg_seq.or(turn_started_seq);
    let (text, handoff_commit) = match anchor_seq {
        Some(seq) => {
            let (session_id, provider, has_native_thread) = {
                let state = live.inner.lock().await;
                (
                    state.session.id.clone(),
                    state.session.provider,
                    state.session.external_id.is_some(),
                )
            };
            let disconnected =
                continuity::recover_disconnected_tail(engine, &session_id, seq).await;
            let switch_boundary = disconnected.as_ref().and_then(|d| d.switch_boundary);
            let disconnected_start = disconnected.as_ref().map(|d| d.start_seq);
            let (handoff_section, commit) = handoff::prepare_cross_agent_handoff(
                engine,
                &session_id,
                provider,
                seq,
                has_native_thread,
                switch_boundary,
                disconnected_start,
            )
            .await;
            let mut sections = Vec::with_capacity(2);
            if let Some(section) = handoff_section {
                sections.push(section);
            }
            if let Some(tail) = disconnected {
                sections.push(tail.section);
            }
            if let Some(id) = &answering_question_id {
                let state = live.inner.lock().await;
                if let Some(context) = question_context(&state, id, commit.is_some()) {
                    sections.push(context);
                }
            }
            let composed = if sections.is_empty() {
                input.text
            } else {
                format!(
                    "{}\n\n{}\n{}",
                    sections.join("\n\n"),
                    continuity::latest_label(kind),
                    input.text
                )
            };
            (composed, commit)
        }
        None => (input.text, None),
    };
    let delivery_id = if handoff_commit.is_some() || answering_question_id.is_some() {
        let mut state = live.inner.lock().await;
        let active = state
            .current_turn
            .as_mut()
            .filter(|t| t.id == turn_id)
            .ok_or_else(|| ProviderError::Process("轮次已结束".into()))?;
        active.handoff = handoff_commit;
        // 自动继续重投时本次不带回答，保留本轮尚未确认的那一条。
        if let Some(text) = raw_text {
            active.answer = Some((text, actor));
        }
        Some(turn_id)
    } else {
        None
    };
    let images = input.images;
    if let Some(turn) = live.inner.lock().await.current_turn.as_mut() {
        if user_msg_seq.is_some() {
            turn.user_msg_seq = user_msg_seq;
        }
        if !turn.produced {
            turn.input = Some(TurnInput {
                delivery_id: None,
                text: text.clone(),
                images: images.clone(),
            });
        }
    }
    driver
        .send_turn(TurnInput {
            delivery_id,
            text,
            images,
        })
        .await
}

/// 只确认同代同轮的输入。成功终态也能证明已送达。
pub(in crate::sessions) async fn confirm_delivery(
    engine: &Engine,
    live: &LiveSession,
    expected: Option<&str>,
) {
    let (handoff, answer) = {
        let mut state = live.inner.lock().await;
        let Some(turn) = state
            .current_turn
            .as_mut()
            .filter(|t| expected.is_none_or(|id| t.id == id))
        else {
            return;
        };
        (
            turn.handoff.take(),
            turn.answer.take().zip(turn.answering_question_id.clone()),
        )
    };
    if let Some(commit) = handoff {
        commit.commit(engine).await;
    }
    if let Some(((text, actor), qid)) = answer
        && let Err(err) = resolve_deferred_question(engine, live, &text, actor, &qid).await
    {
        tracing::error!(%qid,"回答已投递，保存失败：{err}");
    }
}
