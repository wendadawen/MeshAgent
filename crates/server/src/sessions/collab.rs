//! 对话内协作会话层接口：独立派工授权、按轮次持久化启动与终态、显式确认与合并自动继续。

mod live;
mod read;
mod wake;

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{
    CollabTurn, CollabTurnStatus, Event, EventEnvelope, ModelInfo, PermissionMode, ProviderKind,
    Session, TurnKind,
};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{FinishedTurn, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::{LaunchMode, TurnOutcome, TurnSpec, launch_turn_as};
use crate::storage::StoreError;

pub(in crate::sessions) use live::publish_collab_turn_locked;
pub use read::CollabTurnOutput;
pub use wake::PendingCollabQuestion;

pub const DELEGATED_MODELS_KEY: &str = "delegated_models";
pub(super) const MAX_COLLAB_ERROR_CHARS: usize = 512;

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
}

impl<'a> CollabFinish<'a> {
    pub(super) fn async_turn(parent_id: Option<&'a str>) -> Option<Self> {
        parent_id.map(|parent_id| Self {
            parent_id,
            force_handled: false,
        })
    }
}

/// 协作轮次终态参数：由回合终态推导，供 `finalize_collab_turn` 一次性回写。
struct TurnEnd<'a> {
    status: CollabTurnStatus,
    end_seq: Option<u64>,
    err_detail: Option<&'a str>,
    child_archived: bool,
    force_handled: bool,
}

/// 清洗模型 ID 列表：去首尾空白、丢弃空串并按首次出现顺序去重。
pub fn clean_model_ids(raw: Vec<String>) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::with_capacity(raw.len());
    for id in raw {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !cleaned.iter().any(|x| x == trimmed) {
            cleaned.push(trimmed.to_owned());
        }
    }
    cleaned
}

/// 清洗全局派工授权表：每个厂商的模型 ID 经 `clean_model_ids` 清洗并丢弃空桶（缺省空表 = 全拒绝）。
pub fn clean_delegated_models(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    raw.into_iter()
        .filter_map(|(provider, ids)| {
            let ids = clean_model_ids(ids);
            (!ids.is_empty()).then_some((provider, ids))
        })
        .collect()
}

/// 读取独立全局派工授权配置（优先使用内存注入缓存，未注入时回退读取存储；缺省或损坏均视为全拒绝）。
async fn load_raw_delegated_models(
    engine: &Engine,
) -> Result<BTreeMap<ProviderKind, Vec<String>>, SessionError> {
    if let Some(cached) = engine.delegated_models.read().await.as_ref() {
        return Ok(cached.clone());
    }
    let raw = engine
        .store
        .get_meta(DELEGATED_MODELS_KEY)
        .await
        .map_err(engine::map_store)?;
    let Some(json) = raw else {
        return Ok(BTreeMap::new());
    };
    match serde_json::from_str::<BTreeMap<ProviderKind, Vec<String>>>(&json) {
        Ok(map) => Ok(clean_delegated_models(map)),
        Err(err) => {
            tracing::warn!("全局派工授权配置已损坏，按全拒绝处理：{err}");
            Ok(BTreeMap::new())
        }
    }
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
pub(super) async fn publish_turn_finished(
    engine: &Engine,
    finished: &FinishedTurn,
    outcome: TurnOutcome,
    collab: Option<CollabFinish<'_>>,
) -> Result<EventEnvelope, SessionError> {
    let TurnOutcome {
        ok,
        interrupted,
        error,
        usage,
    } = outcome;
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
    // 必须先确保 `TurnFinished` 落盘成功，再回写协作轮次终态并广播；
    // 避免事件落盘失败时静默写入未广播的 `Done` 轮次导致父会话永久丢失唤醒。
    let envelope = engine
        .store
        .append_event(Some(session_id), event)
        .await
        .map_err(engine::map_store)?;
    let mut finalized_turn = None;
    if let Some(meta) = collab {
        let end = TurnEnd {
            status,
            end_seq: Some(envelope.seq),
            err_detail: err_detail.as_deref(),
            child_archived: finished.session.archived,
            force_handled: meta.force_handled,
        };
        match finalize_collab_turn(engine, meta.parent_id, session_id, &finished.turn_id, end).await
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

/// 按精确 `(parent_id, child_id, turn_id)` 将进行中协作轮次推进到终态；已终态或并发闭合冲突安全忽略。
async fn finalize_collab_turn(
    engine: &Engine,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
    end: TurnEnd<'_>,
) -> Result<Option<CollabTurn>, SessionError> {
    let TurnEnd {
        status,
        end_seq,
        err_detail,
        child_archived,
        force_handled,
    } = end;
    if status == CollabTurnStatus::Running {
        return Ok(None);
    }
    let Some(existing) = engine
        .store
        .get_collab_turn(parent_id, child_id, Some(turn_id))
        .await
        .map_err(engine::map_store)?
    else {
        return Ok(None);
    };
    if existing.status != CollabTurnStatus::Running {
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
        Ok(saved) => Ok(Some(saved)),
        Err(StoreError::Conflict(reason)) => {
            tracing::debug!(parent_id, child_id, turn_id, %reason, "协作轮次已被并发闭合，跳过覆盖");
            Ok(None)
        }
        Err(err) => Err(engine::map_store(err)),
    }
}

impl SessionManager {
    /// 仅读取存储或缓存中是否配置了全局派工授权（零外部 CLI 探测，供 Hub 启动阶段即时初始化使用）。
    pub async fn has_configured_delegated_models(&self) -> Result<bool, SessionError> {
        Ok(!load_raw_delegated_models(&self.engine).await?.is_empty())
    }

    /// 查询独立全局派工授权与当前可用厂商模型的交集（默认空 = 全拒绝，绝不继承 `enabled_models`）。
    pub async fn delegated_models(
        &self,
    ) -> Result<BTreeMap<ProviderKind, Vec<ModelInfo>>, SessionError> {
        Ok(self.delegated_models_with_probe_state().await?.0)
    }

    /// 同 `delegated_models`，并额外返回“是否存在已配置厂商探测未得到结果”：
    /// `probe_one` 返回 `None` 或探测任务 join 失败视为瞬时失败（`true`）；
    /// `info.available == false` 属于厂商确实不可用，不算探测失败。多厂商并发探测，避免串行等待叠加延迟。
    pub async fn delegated_models_with_probe_state(
        &self,
    ) -> Result<(BTreeMap<ProviderKind, Vec<ModelInfo>>, bool), SessionError> {
        let configured = load_raw_delegated_models(&self.engine).await?;
        if configured.is_empty() {
            return Ok((BTreeMap::new(), false));
        }
        let mut set = tokio::task::JoinSet::new();
        for (provider, ids) in configured {
            let providers = Arc::clone(&self.engine.providers);
            set.spawn(async move { (provider, ids, providers.probe_one(provider).await) });
        }
        let mut allowed = BTreeMap::new();
        let mut probe_failed = false;
        while let Some(joined) = set.join_next().await {
            let Ok((provider, ids, probed)) = joined else {
                tracing::warn!("派工授权模型探测任务异常退出");
                probe_failed = true;
                continue;
            };
            let Some(info) = probed else {
                tracing::warn!(provider = provider.as_str(), "派工授权模型探测未返回结果");
                probe_failed = true;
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
        Ok((allowed, probe_failed))
    }

    /// 检查指定 `(provider, model)` 是否同时处于全局派工授权清单且当前厂商可用（默认拒绝）。
    pub(super) async fn is_model_delegated(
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
        let text = text.trim();
        if text.is_empty() {
            return Err(SessionError::InvalidInput("派发内容不能为空".into()));
        }
        let live = self.live_for(child_id).await?;
        let child_provider_model = {
            let state = live.inner.lock().await;
            (state.session.provider, state.session.model.clone())
        };
        // 在获取 child.action 锁前先探测模型授权，避免慢 CLI 探测阻塞打断/归档子会话。
        if !self
            .is_model_delegated(child_provider_model.0, &child_provider_model.1)
            .await?
        {
            return Err(SessionError::InvalidInput(format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                child_provider_model.0.as_str(),
                child_provider_model.1
            )));
        }
        let _action = live.action.lock().await;
        let child_snapshot = {
            let state = live.inner.lock().await;
            Self::check_owned_child(&state.session, parent_id)?;
            if state.session.provider != child_provider_model.0
                || state.session.model != child_provider_model.1
            {
                return Err(SessionError::Busy);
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
        self.ensure_collab_dispatch_allowed(parent_id, &child_snapshot, false)
            .await?;
        let dispatch = self
            .next_collab_dispatch(parent_id, child_id, turn_id)
            .await?;
        live.touch().await;
        // 派工方需同步得知拉起失败（否则父会话会误以为已开工并永久等待），故此处保持同步预热并强制 Warm 投递。
        live.ensure_driver(&self.engine).await?;
        let spec = TurnSpec::collab(TurnKind::Chat, text, dispatch);
        let launched = launch_turn_as(&self.engine, &live, spec, LaunchMode::Warm).await?;
        launched
            .collab
            .ok_or_else(|| SessionError::Storage("协作轮次启动记录缺失".into()))
    }

    /// 校验父子派工权限、授权模型（可选实时探测）与并发子会话上限（派工与父代答共用）。
    pub(super) async fn ensure_collab_dispatch_allowed(
        &self,
        parent_id: &str,
        child_snapshot: &Session,
        check_model: bool,
    ) -> Result<(), SessionError> {
        let parent = self.ensure_active_top_parent(parent_id).await?;
        if parent.permission != PermissionMode::Auto
            && child_snapshot.permission == PermissionMode::Auto
        {
            return Err(SessionError::InvalidInput(
                "Ask 模式父会话无权向 Auto 模式子会话派发指令".into(),
            ));
        }
        if check_model
            && !self
                .is_model_delegated(child_snapshot.provider, &child_snapshot.model)
                .await?
        {
            return Err(SessionError::InvalidInput(format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                child_snapshot.provider.as_str(),
                child_snapshot.model
            )));
        }
        if self.running_child_ids(parent_id).await?.len() >= Self::MAX_RUNNING_CHILDREN {
            return Err(SessionError::InvalidInput(format!(
                "父会话同时运行的子会话已达上限 {}，请等待部分子会话完成后再派发",
                Self::MAX_RUNNING_CHILDREN
            )));
        }
        Ok(())
    }

    /// 由持有子会话操作锁的派工和父代答路径共用。
    pub(super) async fn next_collab_dispatch(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
    ) -> Result<CollabDispatch, SessionError> {
        let turn_id_str = turn_id.to_string();
        let Some(round) = self
            .engine
            .store
            .next_collab_round(parent_id, child_id, &turn_id_str)
            .await
            .map_err(engine::map_store)?
        else {
            return Err(SessionError::InvalidInput("协作轮次 ID 已存在".into()));
        };
        Ok(CollabDispatch {
            parent_id: parent_id.to_owned(),
            turn_id,
            round,
        })
    }

    /// 按父会话与明确终态 `turn_id` 列表幂等标记已处理（`Running` 轮次与其他父会话轮次绝不被消费），
    /// 并仅为本次真实更新的轮次发布父归属增量通知。
    pub async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
    ) -> Result<u64, SessionError> {
        self.ensure_top_level_parent(parent_id).await?;
        let changed =
            live::mark_and_publish_handled(&self.engine, parent_id, turn_ids, now_ms()).await?;
        Ok(changed.len() as u64)
    }
}

#[cfg(test)]
mod tests;
