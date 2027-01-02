//! 子会话提问超时无人回答时由 Hub 代答；以及归属子会话的按需装载。

use std::sync::Arc;

use mesh_protocol::{DecisionActor, QuestionAnswer, QuestionItem};

use crate::sessions::SessionError;
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{TurnSpec, launch_turn};

pub(crate) const HUB_ANSWER: &str = "主会话暂时没空，请按你推荐的做法继续；不可撤销或影响范围外的事先跳过，并在结果里写明你替主会话做了什么决定。";

/// 能填文字的题直接写代答；只能选的题取标了推荐的选项，没有就取第一项。
fn hub_answers(items: &[QuestionItem]) -> Vec<QuestionAnswer> {
    items
        .iter()
        .map(|item| {
            let pick = (!item.allow_text)
                .then(|| {
                    item.options
                        .iter()
                        .find(|o| {
                            o.label.contains("推荐")
                                || o.label.to_ascii_lowercase().contains("recommend")
                        })
                        .or_else(|| item.options.first())
                })
                .flatten();
            QuestionAnswer {
                item_id: item.id.clone(),
                option_ids: pick.map(|o| o.id.clone()).into_iter().collect(),
                text: if item.allow_text {
                    HUB_ANSWER.into()
                } else {
                    String::new()
                },
            }
        })
        .collect()
}

impl SessionManager {
    /// 获取直属子会话活跃实例；若处于冷态但存储中仍存在对应的 `deferred + awaiting_parent` 提问，按需装载。
    pub(super) async fn load_owned_child_live_for_question(
        &self,
        parent_id: &str,
        child_id: &str,
        question_id: &str,
    ) -> Result<Option<Arc<LiveSession>>, SessionError> {
        if let Some(live) = self.existing_owned_child_live(parent_id, child_id).await? {
            return Ok(Some(live));
        }
        let deferred =
            crate::sessions::records::load_pending_deferred_questions(&self.engine, child_id).await;
        if deferred
            .iter()
            .any(|q| q.id == question_id && q.deferred && q.awaiting_parent)
        {
            Ok(Some(self.live_for(child_id).await?))
        } else {
            Ok(None)
        }
    }

    /// 代答一条仍在等父会话的提问。`Ok(false)` 表示提问已结束；子会话暂时接不了返回 `Busy`。
    pub(crate) async fn answer_question_as_hub(
        &self,
        child_id: &str,
        question_id: &str,
        created_at: i64,
    ) -> Result<bool, SessionError> {
        let live = self.live_for(child_id).await?;
        let _action = live.action.lock().await;
        let (question, driver) = {
            let state = live.inner.lock().await;
            let found = state
                .pending_questions
                .iter()
                .find(|q| q.id == question_id && q.created_at == created_at && q.awaiting_parent);
            let Some(question) = found.filter(|_| !state.session.archived) else {
                return Ok(false);
            };
            // 已有回答在路上，或子会话暂时接不了新一轮。
            if state.in_flight_deferred_answers.contains_key(question_id)
                || (question.deferred
                    && (is_busy(state.session.status)
                        || state.gate == QueueGate::Held
                        || !state.queue.is_empty()))
            {
                return Err(SessionError::Busy);
            }
            (question.clone(), state.driver.clone())
        };
        if question.deferred {
            let spec = TurnSpec::hidden_system(HUB_ANSWER)
                .with_answering_question(question_id)
                .answered_by(DecisionActor::Hub);
            launch_turn(&self.engine, &live, spec).await?;
        } else {
            let driver = driver.ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?;
            let answers = hub_answers(&question.items);
            // 记录实际交回的内容：替它选了选项时写选项。
            let summary = if answers.iter().any(|a| !a.option_ids.is_empty()) {
                mesh_providers::question_summary(&question.items, &answers)
                    .map_err(|err| SessionError::Provider(err.to_string()))?
            } else {
                HUB_ANSWER.into()
            };
            self.answer_blocking_question(
                &live,
                &driver,
                question_id,
                &answers,
                &summary,
                DecisionActor::Hub,
            )
            .await?;
        }
        Ok(true)
    }
}
