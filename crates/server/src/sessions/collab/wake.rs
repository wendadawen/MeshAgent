//! 协作续跑、子提问权威查询与受限唤醒原语：校验授权/暂停/真人优先，严格按实际可见轮次确认回执。

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurn, CollabTurnStatus, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::collab::PendingCollabTurn;
use crate::sessions::engine;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};
use crate::util::truncate_chars;

const MAX_COLLAB_CONTINUE_PROMPT_CHARS: usize = 16_000;

/// 父会话唤醒门禁结论。
enum WakeGate {
    Ready,
    Busy,
    Reject(SessionError),
}

impl SessionManager {
    /// 分批合并续跑原语：调用方显式返回 `(提示词, 本批交付 turn_id 列表)`，
    /// 仅在空闲、未暂停、有协作授权、无真人排队且无待审批/提问时起单次系统续跑；
    /// 仅确认属于当前未处理集合且在最终送交驱动的提示词中完整可见的轮次。
    pub async fn try_collab_continue_batch<F>(
        &self,
        parent_id: &str,
        format_batch: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> (String, Vec<String>),
    {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        if !matches!(
            self.parent_wake_gate(&live, parent_id).await?,
            WakeGate::Ready
        ) {
            return Ok(Vec::new());
        }
        let pending = self.collect_valid_unhandled_turns(parent_id).await?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        live.touch().await;
        // 同步预热须在 `live.action` 锁外执行，返回后复核门禁后以同一份快照生成提示与回执。
        drop(_action);
        let _action = live.ensure_driver_and_lock(&self.engine).await?;
        if !matches!(
            self.parent_wake_gate(&live, parent_id).await?,
            WakeGate::Ready
        ) {
            return Ok(Vec::new());
        }
        let pending = self.collect_valid_unhandled_turns(parent_id).await?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let (raw_prompt, explicit_ids) = format_batch(&pending);
        let trimmed = raw_prompt.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let bounded_prompt = truncate_chars(trimmed, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        let confirmed_ids = resolve_confirmed_turn_ids(&pending, &explicit_ids, &bounded_prompt);
        if confirmed_ids.is_empty() {
            return Ok(Vec::new());
        }
        launch_turn_as(
            &self.engine,
            &live,
            TurnSpec::hidden_system(&bounded_prompt),
            LaunchMode::Warm,
        )
        .await?;
        // 仍持父 action，事件泵尚不能收尾。仅本轮成功时提交这批回执。
        let selected = pending
            .into_iter()
            .filter(|p| confirmed_ids.contains(&p.turn.turn_id))
            .map(|p| p.turn)
            .collect();
        let mut state = live.inner.lock().await;
        let turn = state.current_turn.as_mut().ok_or(SessionError::Idle)?;
        turn.receipts = confirmed_ids;
        Ok(selected)
    }

    /// 受限协作提问唤醒原语：绝不写 `UserMessage`、绝不写入 `system_queue`。
    /// - `Ok(true)`: 已在父会话空闲、未暂停、具授权且无真人排队/阻塞时发起单次系统续跑；
    /// - `Ok(false)`: 子会话已归档或该提问已结束/已上报，无需唤醒也无需再上报；
    /// - `Err(SessionError::Busy)`: 父会话有活跃运行/待审批回合，可暂留待主动答复、回合结束重试或超时上报；
    /// - `Err(other)`: 父会话已暂停/归档/出错/空闲却挂有人工待处理事项/无协作授权或启动失败，调用方立即上报给人。
    pub async fn try_collab_wake_for_question(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
        created_at: i64,
        prompt: impl FnOnce() -> Option<String>,
    ) -> Result<bool, SessionError> {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id, created_at)
            .await
        {
            return Ok(false);
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id, created_at)
            .await
        {
            return Ok(false);
        }
        match self.parent_wake_gate(&live, parent_id).await? {
            WakeGate::Ready => {}
            WakeGate::Busy => return Err(SessionError::Busy),
            WakeGate::Reject(err) => return Err(err),
        }
        live.touch().await;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id, created_at)
            .await
        {
            return Ok(false);
        }
        drop(_action);
        let _action = live.ensure_driver_and_lock(&self.engine).await?;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id, created_at)
            .await
        {
            return Ok(false);
        }
        match self.parent_wake_gate(&live, parent_id).await? {
            WakeGate::Ready => {}
            WakeGate::Busy => return Err(SessionError::Busy),
            WakeGate::Reject(err) => return Err(err),
        }
        if !self.child_model_configured(child_id).await? {
            return Err(SessionError::InvalidInput("子模型授权已撤销".into()));
        }
        let raw = prompt().ok_or_else(|| SessionError::InvalidInput("提问已到期".into()))?;
        let bounded_prompt = truncate_chars(&raw, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        if bounded_prompt.is_empty() {
            return Ok(false);
        }
        launch_turn_as(
            &self.engine,
            &live,
            TurnSpec::hidden_system(&bounded_prompt),
            LaunchMode::Warm,
        )
        .await?;
        Ok(true)
    }

    /// 快速判断指定主会话是否派发过子会话（O(1) 索引探测，供普通无子会话主会话直接短路跳过协作续跑）。
    pub async fn has_child_sessions(&self, parent_id: &str) -> bool {
        self.engine
            .store
            .has_child_sessions(parent_id)
            .await
            .unwrap_or(true)
    }

    /// 父会话唤醒统一门禁（调用方持父 `action` 锁）：顶层/归档/错误态/暂停/授权依次判定，
    /// 全部通过后：空闲且无待决项为 `Ready`；空闲却挂有待真人处理的 `pending_questions` 或搁置 `queue`
    /// 因不会自然产出 `TurnFinished`，返回 `Reject` 使子提问立即转人工且不消费协作回执；仅有活跃回合时返回 `Busy`。
    async fn parent_wake_gate(
        &self,
        live: &LiveSession,
        parent_id: &str,
    ) -> Result<WakeGate, SessionError> {
        let (status, ready) = {
            let state = live.inner.lock().await;
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "仅顶层主会话支持协作唤醒".into(),
                ));
            }
            if state.session.archived {
                return Ok(WakeGate::Reject(SessionError::Archived));
            }
            if state.session.status == SessionStatus::Error {
                return Ok(WakeGate::Reject(SessionError::InvalidInput(
                    "父会话处于错误状态，子提问直接转人工".into(),
                )));
            }
            let ready = state.session.status == SessionStatus::Idle
                && state.gate != QueueGate::Held
                && state.queue.is_empty()
                && state.system_queue.is_empty()
                && state.pending.is_empty()
                && state.pending_questions.is_empty();
            (state.session.status, ready)
        };
        if self.collab_auto_continue_paused(parent_id).await? {
            return Ok(WakeGate::Reject(SessionError::InvalidInput(
                "父会话已暂停自动继续，子提问直接转人工".into(),
            )));
        }
        // 仅静态读取已配置授权（不做 CLI 探测，且处于父 `action` 锁内，严禁阻塞在探测上）；
        // 撤销全部授权后父会话不再挂载 mesh_team，已无读取子成果工具，不得唤醒或吞掉成果。
        if !self.has_configured_delegated_models().await? {
            return Ok(WakeGate::Reject(SessionError::InvalidInput(
                "全局协作授权已撤销，子提问直接转人工".into(),
            )));
        }
        if ready {
            Ok(WakeGate::Ready)
        } else if status == SessionStatus::Idle {
            Ok(WakeGate::Reject(SessionError::InvalidInput(
                "父会话空闲但挂有人工待处理事项，子提问直接转人工".into(),
            )))
        } else {
            Ok(WakeGate::Busy)
        }
    }

    /// 查询指定顶层会话是否处于协作自动继续暂停态（读取失败时记录告警并保守返回 `false`）。
    pub async fn is_auto_continue_paused(&self, session_id: &str) -> bool {
        match self.collab_auto_continue_paused(session_id).await {
            Ok(paused) => paused,
            Err(err) => {
                tracing::warn!(session_id, "查询协作自动继续暂停状态失败: {err}");
                false
            }
        }
    }

    /// 恢复协作只认用户的实际暂停状态，不能从近期对话反推。
    async fn collab_auto_continue_paused(&self, parent_id: &str) -> Result<bool, SessionError> {
        self.engine
            .store
            .is_auto_continue_paused(parent_id)
            .await
            .map_err(engine::map_store)
    }

    pub(crate) async fn pause_pending_collaboration(&self) -> Result<(), SessionError> {
        self.engine
            .store
            .pause_pending_collaboration()
            .await
            .map_err(engine::map_store)
    }
    pub(crate) async fn pending_collab_parents(
        &self,
        after: u64,
    ) -> Result<std::collections::HashSet<String>, SessionError> {
        self.engine
            .store
            .pending_collab_parents(after)
            .await
            .map_err(engine::map_store)
    }
    pub(crate) async fn child_model_configured(
        &self,
        child_id: &str,
    ) -> Result<bool, SessionError> {
        let child = self.get_session(child_id).await?;
        let models = super::load_raw_delegated_models(&self.engine).await?;
        Ok(models
            .get(&child.provider)
            .is_some_and(|list| list.contains(&child.model)))
    }
    async fn is_child_question_awaiting_parent(
        &self,
        pid: &str,
        cid: &str,
        rid: &str,
        created_at: i64,
    ) -> bool {
        self.list_collab_pending_questions_for_child(cid)
            .await
            .iter()
            .any(|q| q.parent_id == pid && q.request_id == rid && q.created_at == created_at)
    }

    async fn collect_valid_unhandled_turns(
        &self,
        parent_id: &str,
    ) -> Result<Vec<PendingCollabTurn>, SessionError> {
        let unhandled = self
            .engine
            .store
            .list_collab_turns(parent_id, None, true)
            .await
            .map_err(engine::map_store)?;
        if unhandled.is_empty() {
            return Ok(Vec::new());
        }
        let mut attached = self
            .engine
            .store
            .list_child_sessions(parent_id, false)
            .await
            .map_err(engine::map_store)?;
        self.overlay_live_sessions(&mut attached).await;
        let allowed = super::load_raw_delegated_models(&self.engine).await?;
        let valid_children: HashMap<String, String> = attached
            .into_iter()
            .filter(|child| {
                !child.archived
                    && allowed
                        .get(&child.provider)
                        .is_some_and(|ids| ids.contains(&child.model))
            })
            .map(|child| (child.id, child.title))
            .collect();
        let mut pending = Vec::new();
        for turn in unhandled {
            if turn.handled_at.is_some()
                || !matches!(
                    turn.status,
                    CollabTurnStatus::Done | CollabTurnStatus::Error
                )
            {
                continue;
            }
            if let Some(title) = valid_children.get(&turn.child_id) {
                pending.push(PendingCollabTurn {
                    child_title: title.clone(),
                    turn,
                });
            }
        }
        Ok(pending)
    }
}

/// 仅确认属于当前未处理集合、且在最终提示词中完整可见的轮次；
/// 显式 ID 数超过待处理总数（重复或越界注入）即 fail-closed 返回空，绝不扩大确认范围。
fn resolve_confirmed_turn_ids(
    pending: &[PendingCollabTurn],
    explicit_ids: &[String],
    bounded_prompt: &str,
) -> Vec<String> {
    if explicit_ids.len() > pending.len() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::with_capacity(explicit_ids.len());
    for id in explicit_ids {
        let known = pending.iter().any(|p| p.turn.turn_id == *id);
        if known && contains_turn_id(bounded_prompt, id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// 边界安全的 `turn_id` 完整可见性校验：排除前缀误命中与截断省略号处的半截 ID。
fn contains_turn_id(text: &str, turn_id: &str) -> bool {
    if turn_id.is_empty() {
        return false;
    }
    let is_ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(turn_id) {
        let start = offset + pos;
        let end = start + turn_id.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident(c));
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident(c) && c != '…');
        if before_ok && after_ok {
            return true;
        }
        let step = text[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str) -> PendingCollabTurn {
        PendingCollabTurn {
            child_title: "子会话".into(),
            turn: CollabTurn {
                turn_id: id.into(),
                parent_id: "p".into(),
                child_id: "c".into(),
                round: 1,
                status: CollabTurnStatus::Done,
                start_seq: None,
                end_seq: None,
                summary: None,
                error: None,
                handled_at: None,
                created_at: 0,
                finished_at: None,
            },
        }
    }

    #[test]
    fn confirmed_ids_are_subset_of_pending_and_visible_in_prompt() {
        let items = [pending("turn-1"), pending("turn-2")];
        let ids = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let prompt = "已完成 turn-1，turn-22 与 turn-2…";
        // 仅确认完整可见的已知轮次：前缀误命中、截断半截 ID 与未知 ID 都不算。
        assert_eq!(
            resolve_confirmed_turn_ids(&items, &ids(&["turn-1", "turn-2"]), prompt),
            ids(&["turn-1"])
        );
        assert_eq!(
            resolve_confirmed_turn_ids(&items, &ids(&["turn-9"]), "turn-9"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn oversized_explicit_id_list_fails_closed() {
        let items = [pending("turn-1")];
        let flood: Vec<String> = ["turn-1", "turn-1", "turn-x"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        // 显式 ID 数超过待处理总数（重复或越界注入）一律不确认，绝不扩大确认范围。
        assert!(resolve_confirmed_turn_ids(&items, &flood, "turn-1 turn-x").is_empty());
    }
}
