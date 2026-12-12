//! 对话内协作会话层接口：独立派工授权、按轮次持久化启动与终态、显式确认与合并自动继续。

mod live;
mod read;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, ErrorPayload, Event, EventEnvelope, ModelInfo, PermissionMode,
    ProviderKind, Session, SessionStatus, TurnKind, TurnUsage,
};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{FinishedTurn, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::{begin_collab_continue_turn, begin_collab_turn};
use crate::storage::StoreError;

pub(in crate::sessions) use live::publish_collab_turn_locked;
pub use read::CollabTurnOutput;

const DELEGATED_MODELS_KEY: &str = "delegated_models";
pub(super) const MAX_COLLAB_ERROR_CHARS: usize = 512;
const MAX_COLLAB_CONTINUE_PROMPT_CHARS: usize = 16_000;

/// 待合并续跑的有效未处理终态协作轮次（供调用方生成单次系统续跑提示词）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCollabTurn {
    pub child_title: String,
    pub turn: CollabTurn,
}

/// 父派工启动时向 `turn.rs` 传递的精确轮次归属信息。
pub(super) struct CollabDispatch {
    pub parent_id: String,
    pub turn_id: Uuid,
    pub round: u32,
}

/// 协作轮次结束附加上下文（仅由父派发回合传入）。
pub(super) struct CollabFinish<'a> {
    pub parent_id: &'a str,
    pub force_handled: bool,
    pub fallback_end_seq: Option<u64>,
}

impl<'a> CollabFinish<'a> {
    pub(super) fn async_turn(parent_id: Option<&'a str>) -> Option<Self> {
        parent_id.map(|parent_id| Self {
            parent_id,
            force_handled: false,
            fallback_end_seq: None,
        })
    }
}

/// 清洗全局派工授权表：去首尾空白、去重并丢弃空桶（缺省空表 = 全拒绝）。
fn clean_delegated_models(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    raw.into_iter()
        .filter_map(|(provider, ids)| {
            let mut deduped = Vec::new();
            for id in ids {
                let trimmed = id.trim();
                if !trimmed.is_empty() && !deduped.iter().any(|x| x == trimmed) {
                    deduped.push(trimmed.to_owned());
                }
            }
            (!deduped.is_empty()).then_some((provider, deduped))
        })
        .collect()
}

/// 读取独立全局派工授权配置（绝不回落 `enabled_models` 或旧版 `roster`，缺省或损坏均视为全拒绝）。
async fn load_raw_delegated_models(
    engine: &Engine,
) -> Result<BTreeMap<ProviderKind, Vec<String>>, SessionError> {
    let raw = engine
        .store
        .get_meta(DELEGATED_MODELS_KEY)
        .await
        .map_err(engine::map_store)?;
    Ok(raw
        .and_then(|json| serde_json::from_str::<BTreeMap<ProviderKind, Vec<String>>>(&json).ok())
        .map(clean_delegated_models)
        .unwrap_or_default())
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// 在单把 `publish_lock` 内落盘 `TurnFinished`、先回写协作终态再广播事件，杜绝订阅方先看到完成事件却读到 `Running`。
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_turn_finished(
    engine: &Engine,
    finished: &FinishedTurn,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    external_id: Option<String>,
    usage: Option<TurnUsage>,
    collab: Option<CollabFinish<'_>>,
) -> Result<EventEnvelope, SessionError> {
    let err_detail = error.as_ref().map(|e| e.detail.clone());
    let event = Event::TurnFinished {
        turn_id: finished.turn_id.clone(),
        ok,
        interrupted,
        error,
        duration_ms: finished.duration_ms,
        wait_ms: finished.wait_ms,
        model: Some(finished.model_label.clone()),
        provider: Some(finished.provider),
        external_id,
        usage,
    };
    let status = if interrupted {
        CollabTurnStatus::Interrupted
    } else if ok {
        CollabTurnStatus::Done
    } else {
        CollabTurnStatus::Error
    };
    let session_id = finished.session.id.as_str();
    let guard = engine.publish_lock.lock().await;
    let appended = engine
        .store
        .append_event(Some(session_id), event)
        .await
        .map_err(engine::map_store);
    let mut finalized_turn = None;
    if let Some(meta) = collab {
        let end_seq = appended
            .as_ref()
            .ok()
            .map(|env| env.seq)
            .or(meta.fallback_end_seq);
        match finalize_collab_turn(
            engine,
            meta.parent_id,
            session_id,
            &finished.turn_id,
            status,
            end_seq,
            err_detail.as_deref(),
            finished.session.archived,
            meta.force_handled,
        )
        .await
        {
            Ok(saved) => finalized_turn = saved,
            Err(err) => {
                tracing::warn!(
                    parent_id = meta.parent_id,
                    child_id = session_id,
                    turn_id = %finished.turn_id,
                    "回写协作轮次终态失败: {err}"
                );
            }
        }
    }
    let envelope = appended?;
    let _ = engine.events.send(envelope.clone());
    if let Some(turn) = finalized_turn
        && let Err(err) = publish_collab_turn_locked(engine, &guard, turn).await
    {
        tracing::warn!(
            child_id = session_id,
            turn_id = %finished.turn_id,
            "广播协作终态事件失败: {err}"
        );
    }
    Ok(envelope)
}

/// 按精确 `(parent_id, child_id, turn_id)` 将进行中协作轮次推进到终态；已终态、非派工轮或脱离冲突安全忽略。
#[allow(clippy::too_many_arguments)]
async fn finalize_collab_turn(
    engine: &Engine,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
    status: CollabTurnStatus,
    end_seq: Option<u64>,
    err_detail: Option<&str>,
    child_archived: bool,
    force_handled: bool,
) -> Result<Option<CollabTurn>, SessionError> {
    if status == CollabTurnStatus::Running {
        return Ok(None);
    }
    let turns = engine
        .store
        .list_collab_turns(parent_id, Some(child_id), false)
        .await
        .map_err(engine::map_store)?;
    let Some(existing) = turns.into_iter().find(|t| t.turn_id == turn_id) else {
        return Ok(None);
    };
    if existing.status != CollabTurnStatus::Running {
        return Ok(None);
    }
    let child_attached = engine
        .store
        .get_session(child_id)
        .await
        .map_err(engine::map_store)?
        .is_some_and(|c| c.parent_id.as_deref() == Some(parent_id));
    if !child_attached {
        return Ok(None);
    }
    let parent_archived = engine
        .store
        .get_session(parent_id)
        .await
        .map_err(engine::map_store)?
        .is_none_or(|p| p.archived);
    let now = now_ms();
    let handled_at = if force_handled
        || status == CollabTurnStatus::Interrupted
        || child_archived
        || parent_archived
    {
        Some(now)
    } else {
        existing.handled_at
    };
    let clamped_end = match (existing.start_seq, end_seq) {
        (Some(start), Some(end)) if end < start => Some(start),
        (_, end) => end,
    };
    let error = if status == CollabTurnStatus::Error {
        err_detail
            .map(|d| truncate_chars(d, MAX_COLLAB_ERROR_CHARS))
            .filter(|d| !d.is_empty())
    } else {
        None
    };
    let updated = CollabTurn {
        status,
        end_seq: clamped_end,
        summary: None,
        error,
        handled_at,
        finished_at: Some(now),
        ..existing
    };
    match engine.store.upsert_collab_turn(&updated).await {
        Ok(saved)
            if saved.status == updated.status
                && saved.end_seq == updated.end_seq
                && saved.finished_at == updated.finished_at
                && saved.handled_at == updated.handled_at =>
        {
            Ok(Some(saved))
        }
        Ok(_) => Ok(None),
        Err(StoreError::Conflict(reason)) => {
            tracing::debug!(parent_id, child_id, turn_id, %reason, "协作轮次已被并发闭合，跳过覆盖");
            Ok(None)
        }
        Err(err) => Err(engine::map_store(err)),
    }
}

impl SessionManager {
    /// 查询独立全局派工授权与当前可用厂商模型的交集（默认空 = 全拒绝，绝不继承 `enabled_models` 或旧 `roster`）。
    pub async fn delegated_models(
        &self,
    ) -> Result<BTreeMap<ProviderKind, Vec<ModelInfo>>, SessionError> {
        let configured = load_raw_delegated_models(&self.engine).await?;
        if configured.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut allowed = BTreeMap::new();
        for (provider, ids) in configured {
            let Some(info) = self.engine.providers.probe_one(provider).await else {
                continue;
            };
            if !info.available {
                continue;
            }
            let models: Vec<ModelInfo> = ids
                .into_iter()
                .filter_map(|id| info.models.iter().find(|m| m.id == id).cloned())
                .collect();
            if !models.is_empty() {
                allowed.insert(provider, models);
            }
        }
        Ok(allowed)
    }

    /// 检查指定 `(provider, model)` 是否同时处于全局派工授权清单且当前厂商可用（默认拒绝）。
    pub async fn is_model_delegated(
        &self,
        provider: ProviderKind,
        model: &str,
    ) -> Result<bool, SessionError> {
        let model = model.trim();
        if model.is_empty() {
            return Ok(false);
        }
        let configured = load_raw_delegated_models(&self.engine).await?;
        let Some(ids) = configured.get(&provider) else {
            return Ok(false);
        };
        if !ids.iter().any(|id| id == model) {
            return Ok(false);
        }
        let Some(info) = self.engine.providers.probe_one(provider).await else {
            return Ok(false);
        };
        Ok(info.available && info.models.iter().any(|m| m.id == model))
    }

    /// 校验独立派工授权与父子归属后向子会话派发一轮，按准确 `turn_id` 持久化启动并返回已保存的 `CollabTurn`。
    pub async fn dispatch_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
        text: &str,
    ) -> Result<CollabTurn, SessionError> {
        self.dispatch_child_turn_inner(parent_id, child_id, turn_id, text, true)
            .await
    }

    /// 内部统一父派工路径（供 `dispatch_child_turn` 与 `dispatch_collab_turn` 共用，绝不复制新引擎）。
    pub(super) async fn dispatch_child_turn_inner(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
        text: &str,
        require_delegation: bool,
    ) -> Result<CollabTurn, SessionError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(SessionError::InvalidInput("派发内容不能为空".into()));
        }
        let live = self.live_for(child_id).await?;
        let _action = live.action.lock().await;
        let child_snapshot = {
            let state = live.inner.lock().await;
            if state.session.parent_id.as_deref() != Some(parent_id) {
                return Err(SessionError::InvalidInput("无权向该子会话派发".into()));
            }
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            if state.pending_questions.iter().any(|q| q.deferred) {
                return Err(SessionError::InvalidInput(
                    "请先处理子会话的待回答问题".into(),
                ));
            }
            state.session.clone()
        };
        let parent = self.get_session(parent_id).await?;
        if parent.archived {
            return Err(SessionError::Archived);
        }
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput(
                "仅顶层主会话允许派发协作轮次".into(),
            ));
        }
        if require_delegation {
            if parent.permission != PermissionMode::Auto
                && child_snapshot.permission == PermissionMode::Auto
            {
                return Err(SessionError::InvalidInput(
                    "Ask 模式父会话无权向 Auto 模式子会话派发指令".into(),
                ));
            }
            if !self
                .is_model_delegated(child_snapshot.provider, &child_snapshot.model)
                .await?
            {
                return Err(SessionError::InvalidInput(format!(
                    "模型 {}:{} 未获全局派工授权或当前不可用",
                    child_snapshot.provider.as_str(),
                    child_snapshot.model
                )));
            }
        }
        let existing = self
            .engine
            .store
            .list_collab_turns(parent_id, Some(child_id), false)
            .await
            .map_err(engine::map_store)?;
        let turn_id_str = turn_id.to_string();
        if existing.iter().any(|t| t.turn_id == turn_id_str) {
            return Err(SessionError::InvalidInput("协作轮次 ID 已存在".into()));
        }
        let round = existing
            .iter()
            .map(|t| t.round)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        live.touch().await;
        live.ensure_driver(&self.engine).await?;
        let dispatch = CollabDispatch {
            parent_id: parent_id.to_owned(),
            turn_id,
            round,
        };
        begin_collab_turn(&self.engine, &live, TurnKind::Chat, text, dispatch).await
    }

    /// 落盘并广播一条归属父会话的协作轮次增量通知（自动脱敏，不含正文、工具或敏感信息）。
    pub async fn publish_collab_turn(
        &self,
        turn: CollabTurn,
    ) -> Result<EventEnvelope, SessionError> {
        self.ensure_top_level_parent(&turn.parent_id).await?;
        live::publish_collab_turn(&self.engine, turn).await
    }

    /// 按父会话与明确终态 `turn_id` 列表幂等标记已处理（`Running` 轮次与其他父会话轮次绝不被消费），
    /// 并仅为本次真实更新的轮次发布父归属增量通知。
    pub async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
    ) -> Result<u64, SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let (updated, _) =
            live::mark_and_publish_handled(&self.engine, parent_id, turn_ids, now_ms()).await?;
        Ok(updated)
    }

    /// 按父会话串行校验并合并当前全部有效未处理终态协作轮次，仅在空闲、未暂停、无真人排队且无待审批/提问时起单次系统续跑。
    /// 不写入 `system_queue`；仅在驱动确认启动本轮后，按本次合并的具体 `turn_id` 批置 `handled_at` 并返回已消费轮次。
    pub async fn try_collab_continue<F>(
        &self,
        parent_id: &str,
        format_prompt: F,
    ) -> Result<Vec<CollabTurn>, SessionError>
    where
        F: FnOnce(&[PendingCollabTurn]) -> String,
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
        if self
            .engine
            .store
            .is_auto_continue_paused(parent_id)
            .await
            .map_err(engine::map_store)?
        {
            return Ok(Vec::new());
        }
        let pending = self.collect_valid_unhandled_turns(parent_id).await?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let prompt = format_prompt(&pending);
        let bounded_prompt = truncate_chars(&prompt, MAX_COLLAB_CONTINUE_PROMPT_CHARS);
        if bounded_prompt.is_empty() {
            return Ok(Vec::new());
        }
        live.touch().await;
        live.ensure_driver(&self.engine).await?;
        begin_collab_continue_turn(&self.engine, &live, &bounded_prompt).await?;
        let now = now_ms();
        let turn_ids: Vec<String> = pending.iter().map(|p| p.turn.turn_id.clone()).collect();
        let (_, consumed) =
            live::mark_and_publish_handled(&self.engine, parent_id, &turn_ids, now).await?;
        Ok(consumed)
    }

    pub(super) async fn ensure_top_level_parent(
        &self,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        let parent = self.get_session(parent_id).await?;
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput("目标会话不是顶层主会话".into()));
        }
        Ok(parent)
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

#[cfg(test)]
mod tests;
