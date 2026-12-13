//! 协作续跑与子提问受限唤醒原语：校验授权/暂停/真人优先，严格按实际可见轮次确认回执。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurn, CollabTurnStatus, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::collab::{PendingCollabTurn, live, truncate_chars};
use crate::sessions::engine::{self, now_ms};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::begin_collab_continue_turn;

const MAX_COLLAB_CONTINUE_PROMPT_CHARS: usize = 16_000;

impl SessionManager {
    /// 按父会话串行校验并合并当前全部有效未处理终态协作轮次，仅在空闲、未暂停、有协作授权、
    /// 无真人排队且无待审批/提问时起单次系统续跑；不写入 `system_queue` 或 `UserMessage`。
    /// 若提示词超长被截断，仅确认截断后仍完整可见的 `turn_id`；若无任何可确认轮次则拒绝空唤醒。
    pub async fn try_collab_continue<F>(
        &self,
        parent_id: &str,
        format_prompt: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> String,
    {
        self.try_collab_continue_inner(parent_id, |pending| (format_prompt(pending), None))
            .await
    }

    /// 分批合并续跑原语：调用方显式返回 `(提示词, 本批交付 turn_id 列表)`，
    /// 仅确认属于当前未处理集合且在最终送交驱动的提示词中完整可见的轮次。
    pub async fn try_collab_continue_batch<F>(
        &self,
        parent_id: &str,
        format_batch: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> (String, Vec<String>),
    {
        self.try_collab_continue_inner(parent_id, |pending| {
            let (prompt, ids) = format_batch(pending);
            (prompt, Some(ids))
        })
        .await
    }

    async fn try_collab_continue_inner<F>(
        &self,
        parent_id: &str,
        build: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> (String, Option<Vec<String>>),
    {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        {
            let state = live.inner.lock().await;
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "仅顶层主会话支持协作自动继续".into(),
                ));
            }
            if state.session.archived
                || state.session.status != SessionStatus::Idle
                || !state.queue.is_empty()
                || !state.pending.is_empty()
                || !state.pending_questions.is_empty()
            {
                return Ok(Vec::new());
            }
        }
        if self.collab_auto_continue_paused(parent_id).await? {
            return Ok(Vec::new());
        }
        let pending = self.collect_valid_unhandled_turns(parent_id).await?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        // 仅在确有未处理协作轮次时才探测可用派工授权，避免无子项的普通对话阻塞在模型探测上；
        // 撤销全部可用授权后父会话 MCP 降级为 history-only，已无读取子成果工具，不得唤醒或吞掉成果。
        if self.delegated_models().await?.is_empty() {
            return Ok(Vec::new());
        }
        let (raw_prompt, explicit_ids) = build(&pending);
        let trimmed = raw_prompt.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let was_truncated = trimmed.chars().count() > MAX_COLLAB_CONTINUE_PROMPT_CHARS;
        let bounded_prompt = truncate_chars(trimmed, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        let confirmed_ids = resolve_confirmed_turn_ids(
            &pending,
            explicit_ids.as_deref(),
            &bounded_prompt,
            was_truncated,
        );
        if confirmed_ids.is_empty() {
            return Ok(Vec::new());
        }
        live.touch().await;
        live.ensure_driver(&self.engine).await?;
        begin_collab_continue_turn(&self.engine, &live, &bounded_prompt).await?;
        let now = now_ms();
        let (_, consumed) =
            live::mark_and_publish_handled(&self.engine, parent_id, &confirmed_ids, now).await?;
        Ok(consumed)
    }

    /// 受限协作提问唤醒原语：绝不写 `UserMessage`、绝不写入 `system_queue`。
    /// - `Ok(true)`: 已在父会话空闲、未暂停、具授权且无真人排队/阻塞时发起单次系统续跑；
    /// - `Ok(false)`: 子会话已脱离/归档或该提问已结束/已上报，无需唤醒也无需再上报；
    /// - `Err(SessionError::Busy)`: 父会话正忙/有真人排队/有待处理审批提问，可暂留待主动答复、空闲再试或超时上报；
    /// - `Err(other)`: 父会话已暂停/归档/出错/无协作授权或驱动启动失败，调用方应立即上报给人。
    pub async fn try_collab_wake_for_question(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
        prompt: &str,
    ) -> Result<bool, SessionError> {
        if self.engine.shutting_down.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let bounded_prompt = truncate_chars(prompt, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        if bounded_prompt.is_empty() {
            return Ok(false);
        }
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        let live = self.live_for(parent_id).await?;
        let _action = live.action.lock().await;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        let (is_idle, has_human_queue, has_blockers) = {
            let state = live.inner.lock().await;
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "仅顶层主会话允许处理子会话提问".into(),
                ));
            }
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.session.status == SessionStatus::Error {
                return Err(SessionError::InvalidInput(
                    "父会话处于错误状态，子提问直接转人工".into(),
                ));
            }
            (
                state.session.status == SessionStatus::Idle,
                !state.queue.is_empty(),
                !state.pending.is_empty() || !state.pending_questions.is_empty(),
            )
        };
        if self.collab_auto_continue_paused(parent_id).await? {
            return Err(SessionError::InvalidInput(
                "父会话已暂停自动继续，子提问直接转人工".into(),
            ));
        }
        if self.delegated_models().await?.is_empty() {
            return Err(SessionError::InvalidInput(
                "全局协作授权已撤销，子提问直接转人工".into(),
            ));
        }
        if !is_idle || has_human_queue || has_blockers {
            return Err(SessionError::Busy);
        }
        live.touch().await;
        live.ensure_driver(&self.engine).await?;
        if !self
            .is_child_question_awaiting_parent(parent_id, child_id, request_id)
            .await
        {
            return Ok(false);
        }
        begin_collab_continue_turn(&self.engine, &live, &bounded_prompt).await?;
        Ok(true)
    }

    /// 恢复协作只认用户的实际暂停状态，不能从近期对话反推。
    pub(crate) async fn collab_auto_continue_paused(
        &self,
        parent_id: &str,
    ) -> Result<bool, SessionError> {
        self.engine
            .store
            .is_auto_continue_paused(parent_id)
            .await
            .map_err(engine::map_store)
    }

    /// 只读活跃子会话的待答 ID；提问可能跨轮保留，不能只看会话状态。
    pub(crate) async fn pending_child_question_ids(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Vec<String> {
        let Some(live) = self.lives.lock().await.get(child_id).cloned() else {
            return Vec::new();
        };
        let state = live.inner.lock().await;
        if state.session.archived || state.session.parent_id.as_deref() != Some(parent_id) {
            return Vec::new();
        }
        state
            .pending_questions
            .iter()
            .filter(|q| q.awaiting_parent)
            .map(|q| q.id.clone())
            .collect()
    }

    async fn is_child_question_awaiting_parent(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
    ) -> bool {
        let Some(child_live) = self.lives.lock().await.get(child_id).cloned() else {
            return false;
        };
        let state = child_live.inner.lock().await;
        !state.session.archived
            && state.session.parent_id.as_deref() == Some(parent_id)
            && state
                .pending_questions
                .iter()
                .any(|q| q.id == request_id && q.awaiting_parent)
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
        let attached = self
            .engine
            .store
            .list_child_sessions(parent_id, false)
            .await
            .map_err(engine::map_store)?;
        let mut valid_children: HashMap<String, String> = HashMap::with_capacity(attached.len());
        for mut child in attached {
            if let Some(live) = self.lives.lock().await.get(&child.id).cloned() {
                child = live.inner.lock().await.session.clone();
            }
            if !child.archived && child.parent_id.as_deref() == Some(parent_id) {
                valid_children.insert(child.id, child.title);
            }
        }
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

fn resolve_confirmed_turn_ids(
    pending: &[PendingCollabTurn],
    explicit_ids: Option<&[String]>,
    bounded_prompt: &str,
    was_truncated: bool,
) -> Vec<String> {
    let valid_ids: HashSet<&str> = pending.iter().map(|p| p.turn.turn_id.as_str()).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    match explicit_ids {
        Some(ids) => {
            for id in ids {
                let id_str = id.as_str();
                if valid_ids.contains(id_str)
                    && contains_turn_id(bounded_prompt, id_str)
                    && seen.insert(id_str)
                {
                    out.push(id.clone());
                }
            }
        }
        None => {
            for item in pending {
                let id_str = item.turn.turn_id.as_str();
                if (!was_truncated || contains_turn_id(bounded_prompt, id_str))
                    && seen.insert(id_str)
                {
                    out.push(item.turn.turn_id.clone());
                }
            }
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
