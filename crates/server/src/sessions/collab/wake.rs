//! 协作续跑、子提问权威查询与受限唤醒原语：校验授权/暂停/真人优先，严格按实际可见轮次确认回执。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurn, CollabTurnStatus, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::collab::{PendingCollabTurn, live, truncate_chars};
use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::begin_collab_continue_turn;

const MAX_COLLAB_CONTINUE_PROMPT_CHARS: usize = 16_000;

/// 直属未归档子会话中等待父会话处理的待决提问快照（直接查询内存活跃态 `lives`，无影子状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCollabQuestion {
    pub parent_id: String,
    pub child_id: String,
    pub child_title: String,
    pub request_id: String,
    pub prompt: String,
    pub deferred: bool,
    pub created_at: i64,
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
        // 撤销全部可用授权后父会话不再挂载 mesh_team，已无读取子成果工具，不得唤醒或吞掉成果。
        if self.delegated_models().await?.is_empty() {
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
        live.touch().await;
        live.ensure_driver(&self.engine).await?;
        begin_collab_continue_turn(&self.engine, &live, &bounded_prompt).await?;
        live::mark_and_publish_handled(&self.engine, parent_id, &confirmed_ids, now_ms()).await
    }

    /// 受限协作提问唤醒原语：绝不写 `UserMessage`、绝不写入 `system_queue`。
    /// - `Ok(true)`: 已在父会话空闲、未暂停、具授权且无真人排队/阻塞时发起单次系统续跑；
    /// - `Ok(false)`: 子会话已归档或该提问已结束/已上报，无需唤醒也无需再上报；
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

    /// 权威只读查询待父会话处理的子会话提问列表（直接查询内存活跃态 `lives`，不维护影子状态）：
    /// - `parent_id = Some(pid)`：返回该父会话下所有未归档直属子会话的待父处理提问；
    /// - `parent_id = None`：返回全部活跃父会话下的待父处理子提问。
    ///
    /// 按 `(created_at, child_id, request_id)` 升序排列。
    pub async fn list_collab_pending_questions(
        &self,
        parent_id: Option<&str>,
    ) -> Vec<PendingCollabQuestion> {
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut items = Vec::new();
        for live in snapshot {
            let state = live.inner.lock().await;
            if state.session.archived || state.pending_questions.is_empty() {
                continue;
            }
            let Some(ref pid) = state.session.parent_id else {
                continue;
            };
            if parent_id.is_some_and(|expected| expected != pid.as_str()) {
                continue;
            }
            for q in state.pending_questions.iter().filter(|q| q.awaiting_parent) {
                items.push(PendingCollabQuestion {
                    parent_id: pid.clone(),
                    child_id: state.session.id.clone(),
                    child_title: state.session.title.clone(),
                    request_id: q.id.clone(),
                    prompt: q.summary(),
                    deferred: q.deferred,
                    created_at: q.created_at,
                });
            }
        }
        items.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.child_id.cmp(&b.child_id))
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        items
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
        let live_refs: Vec<_> = {
            let lives = self.lives.lock().await;
            attached.iter().map(|c| lives.get(&c.id).cloned()).collect()
        };
        let mut valid_children: HashMap<String, String> = HashMap::with_capacity(attached.len());
        for (mut child, live) in attached.into_iter().zip(live_refs) {
            if let Some(live) = live {
                child = live.inner.lock().await.session.clone();
            }
            if !child.archived {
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
    explicit_ids: &[String],
    bounded_prompt: &str,
) -> Vec<String> {
    let valid_ids: HashSet<&str> = pending.iter().map(|p| p.turn.turn_id.as_str()).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in explicit_ids {
        let id_str = id.as_str();
        if valid_ids.contains(id_str)
            && contains_turn_id(bounded_prompt, id_str)
            && seen.insert(id_str)
        {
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
