//! 对话内协作会话层接口：独立派工授权、按轮次持久化启动与终态、显式确认与合并自动继续。

mod followup;
mod live;
mod questions;
mod read;
mod wake;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use mesh_protocol::{CollabTurn, ModelInfo, PermissionMode, ProviderKind, TurnKind};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{MAX_LAUNCH_RETRIES, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};
use crate::util::now_ms;

#[cfg(test)]
pub(super) use live::publish_turn_finished;
pub(in crate::sessions) use live::{publish_collab_turn_locked, settle_turn_atomic};
pub use questions::PendingCollabQuestion;
pub(super) use questions::check_parent_answer;
pub use read::CollabTurnOutput;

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

/// 父会话并发派工槽位 RAII 守卫：预热与启动期间占据 `MAX_RUNNING_CHILDREN` 名额，退出自动释放。
pub(crate) struct DispatchSlotGuard {
    slots: Arc<StdMutex<HashMap<String, HashSet<String>>>>,
    parent_id: String,
    child_id: String,
}

pub(super) enum DispatchSource<'a> {
    Spawn(DispatchSlotGuard),
    Message,
    Background,
    Answer(&'a str, i64),
}

impl Drop for DispatchSlotGuard {
    fn drop(&mut self) {
        let mut map = crate::util::lock_unpoisoned(&self.slots);
        if let Some(set) = map.get_mut(&self.parent_id) {
            set.remove(&self.child_id);
            if set.is_empty() {
                map.remove(&self.parent_id);
            }
        }
    }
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

impl SessionManager {
    /// 仅读取存储或缓存中是否配置了全局派工授权（零外部 CLI 探测，供 Hub 启动阶段即时初始化使用）。
    pub async fn has_configured_delegated_models(&self) -> Result<bool, SessionError> {
        Ok(!load_raw_delegated_models(&self.engine).await?.is_empty())
    }

    /// 查询独立全局派工授权与当前可用厂商模型的交集（默认空 = 全拒绝）。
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
        let cache_epoch = self.engine.delegation_probe_cache.read().await.epoch();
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
                self.engine
                    .delegation_probe_cache
                    .write()
                    .await
                    .remove(cache_epoch, provider);
                probe_failed = true;
                continue;
            };
            if !info.available {
                self.engine.delegation_probe_cache.write().await.record(
                    cache_epoch,
                    provider,
                    false,
                    Vec::new(),
                );
                continue;
            }
            let avail_ids: Vec<String> = info.models.iter().map(|m| m.id.clone()).collect();
            self.engine.delegation_probe_cache.write().await.record(
                cache_epoch,
                provider,
                true,
                avail_ids,
            );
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
    /// 探测结果同步写入短期缓存，供 `archive_locks -> child.action` 临界区内无阻塞复核。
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
        let cache_epoch = self.engine.delegation_probe_cache.read().await.epoch();
        let Some(info) = self.engine.providers.probe_one(provider).await else {
            self.engine
                .delegation_probe_cache
                .write()
                .await
                .remove(cache_epoch, provider);
            return Ok(false);
        };
        let avail_ids: Vec<String> = info.models.iter().map(|m| m.id.clone()).collect();
        self.engine.delegation_probe_cache.write().await.record(
            cache_epoch,
            provider,
            info.available,
            avail_ids,
        );
        Ok(info.available && info.models.iter().any(|m| m.id == model))
    }

    /// 临界区内无阻塞复核派工授权：实时读取配置清单并仅查探测缓存，缓存未命中或过期返回 `Ok(None)`。
    pub(super) async fn is_model_delegated_cached(
        &self,
        provider: ProviderKind,
        model: &str,
    ) -> Result<Option<bool>, SessionError> {
        const PROBE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
        let model = model.trim();
        if model.is_empty() {
            return Ok(Some(false));
        }
        let configured = load_raw_delegated_models(&self.engine).await?;
        let Some(ids) = configured.get(&provider) else {
            return Ok(Some(false));
        };
        if !ids.iter().any(|id| id == model) {
            return Ok(Some(false));
        }
        let cache = self.engine.delegation_probe_cache.read().await;
        let Some((at, available, avail_ids)) = cache.get(&provider) else {
            return Ok(None);
        };
        if at.elapsed() > PROBE_CACHE_TTL {
            return Ok(None);
        }
        Ok(Some(*available && avail_ids.iter().any(|id| id == model)))
    }

    /// 校验独立派工授权与父子归属后向子会话派发一轮，按准确 `turn_id` 持久化启动并返回已保存的 `CollabTurn`。
    pub async fn dispatch_collab_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
        text: &str,
    ) -> Result<CollabTurn, SessionError> {
        self.dispatch_child(parent_id, child_id, turn_id, text, DispatchSource::Message)
            .await
    }

    pub(crate) async fn dispatch_spawn(
        &self,
        slot: DispatchSlotGuard,
        text: &str,
    ) -> Result<CollabTurn, SessionError> {
        self.dispatch_child(
            &slot.parent_id.clone(),
            &slot.child_id.clone(),
            Uuid::new_v4(),
            text,
            DispatchSource::Spawn(slot),
        )
        .await
    }

    pub(super) async fn dispatch_child(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
        text: &str,
        source: DispatchSource<'_>,
    ) -> Result<CollabTurn, SessionError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(SessionError::InvalidInput("派发内容不能为空".into()));
        }
        // 先校验子会话归属与归档状态，避免非归属/无效请求污染 `lives` 或触发多余 CLI 探测。
        let preview = self.get_session(child_id).await?;
        Self::check_owned_child(&preview, parent_id)?;
        // 在获取 child.action 锁前先探测模型授权，避免慢 CLI 探测阻塞打断/归档子会话。
        if !self
            .is_model_delegated(preview.provider, &preview.model)
            .await?
        {
            return Err(SessionError::InvalidInput(format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                preview.provider.as_str(),
                preview.model
            )));
        }
        let live = self.live_for(child_id).await?;
        // 先校验权限并占父级并发槽位，再于 `child.action` 锁外预热驱动，避免阻塞 `SessionReset` 与击穿上限。
        let kind = if matches!(source, DispatchSource::Background) {
            TurnKind::System
        } else {
            TurnKind::Chat
        };
        let answer = if let DispatchSource::Answer(qid, at) = &source {
            Some((*qid, *at))
        } else {
            None
        };
        let _slot_guard = match source {
            DispatchSource::Spawn(slot) => slot,
            _ => self.reserve_dispatch_slot(parent_id, child_id).await?,
        };
        live.touch().await;
        // 派工方需同步得知拉起失败，锁序固定为 `archive_locks[parent_id] -> child.action`（与归档完全一致），
        // 消除 ensure_driver 后被并发回收的空窗，并串行阻断父归档插入 reserve_turn 与 upsert_collab_turn 之间。
        let archive_lock = self.archive_locks.get_or_create(parent_id);
        let (_archive_guard, _action) = {
            let mut acquired = None;
            for _ in 0..=MAX_LAUNCH_RETRIES {
                live.ensure_driver(&self.engine).await?;
                let archive_guard = archive_lock.lock().await;
                let action = live.action.lock().await;
                let (has_driver, p, m) = {
                    let mut state = live.inner.lock().await;
                    if state.session.archived {
                        return Err(SessionError::Archived);
                    }
                    let ok = state.driver.is_some();
                    if ok {
                        state.mark_active(now_ms());
                    }
                    (ok, state.session.provider, state.session.model.clone())
                };
                if !has_driver {
                    continue;
                }
                // 仅在临界区内查探测缓存，未命中则释放双锁探测后再重试，防慢 CLI 阻塞归档/打断。
                match self.is_model_delegated_cached(p, &m).await? {
                    Some(true) => {
                        acquired = Some((archive_guard, action));
                        break;
                    }
                    Some(false) => {
                        return Err(SessionError::InvalidInput(format!(
                            "模型 {}:{} 未获全局派工授权或当前不可用",
                            p.as_str(),
                            m
                        )));
                    }
                    None => {
                        drop(action);
                        drop(archive_guard);
                        if !self.is_model_delegated(p, &m).await? {
                            return Err(SessionError::InvalidInput(format!(
                                "模型 {}:{} 未获全局派工授权或当前不可用",
                                p.as_str(),
                                m
                            )));
                        }
                    }
                }
            }
            acquired.ok_or_else(|| SessionError::Provider("会话驱动未就绪".into()))?
        };
        let child_snapshot = {
            let state = live.inner.lock().await;
            Self::check_owned_child(&state.session, parent_id)?;
            if state.session.provider != preview.provider || state.session.model != preview.model {
                return Err(SessionError::Busy);
            }
            if is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            if kind == TurnKind::System
                && (state.gate == crate::sessions::queue_state::QueueGate::Held
                    || !state.queue.is_empty())
            {
                return Err(SessionError::Busy);
            }
            if let Some((qid, at)) = answer {
                if state.in_flight_deferred_answers.contains_key(qid) {
                    return Err(SessionError::Busy);
                }
                let q = state
                    .pending_questions
                    .iter()
                    .find(|q| q.id == qid && q.created_at == at && q.awaiting_parent && q.deferred)
                    .ok_or_else(|| SessionError::NotFound(format!("提问不存在: {qid}")))?;
                check_parent_answer(q, text, state.session.provider)?;
            } else if state.pending_questions.iter().any(|q| q.deferred) {
                return Err(SessionError::InvalidInput(
                    "请先处理子会话的待回答问题".into(),
                ));
            }
            state.session.clone()
        };
        let parent = self.ensure_active_top_parent(parent_id).await?;
        if parent.permission != PermissionMode::Auto
            && child_snapshot.permission == PermissionMode::Auto
        {
            return Err(SessionError::InvalidInput(
                "Ask 模式父会话无权向 Auto 模式子会话派发指令".into(),
            ));
        }
        let dispatch = self
            .engine
            .next_dispatch(parent_id, child_id, turn_id)
            .await?;
        let mut spec = TurnSpec::collab(kind, text, dispatch);
        if let Some((qid, _)) = answer {
            spec = spec.with_answering_question(qid);
        }
        let launched = launch_turn_as(&self.engine, &live, spec, LaunchMode::Warm).await?;
        launched
            .collab
            .ok_or_else(|| SessionError::Storage("协作轮次启动记录缺失".into()))
    }

    /// 先快照预热中的占位，再查运行轮。即使预热在查询期间结束也不会漏计。
    pub(crate) async fn reserve_dispatch_slot(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<DispatchSlotGuard, SessionError> {
        let lock = self.dispatch_slot_locks.get_or_create(parent_id);
        let _guard = lock.lock().await;
        let mut active = crate::util::lock_unpoisoned(&self.dispatch_slots)
            .get(parent_id)
            .cloned()
            .unwrap_or_default();
        if active.contains(child_id) {
            return Err(SessionError::Busy);
        }
        active.extend(
            self.engine
                .store
                .running_collab_children(parent_id)
                .await
                .map_err(engine::map_store)?,
        );
        let max_running = self.max_running_children();
        if !active.contains(child_id) && active.len() >= max_running {
            return Err(SessionError::InvalidInput(format!(
                "父会话同时运行的子会话已达上限 {max_running}，请等待部分子会话完成后再派发"
            )));
        }
        crate::util::lock_unpoisoned(&self.dispatch_slots)
            .entry(parent_id.to_owned())
            .or_default()
            .insert(child_id.to_owned());
        Ok(DispatchSlotGuard {
            slots: Arc::clone(&self.dispatch_slots),
            parent_id: parent_id.to_owned(),
            child_id: child_id.to_owned(),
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

impl Engine {
    async fn next_dispatch(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
    ) -> Result<CollabDispatch, SessionError> {
        let turn_id_str = turn_id.to_string();
        let Some(round) = self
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
}
