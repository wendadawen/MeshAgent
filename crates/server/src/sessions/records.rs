//! 会话落盘、内存装载与字段更新。

use std::sync::Arc;

use mesh_protocol::{
    DecisionActor, PermissionMode, ProviderInfo, ProviderKind, Session, SessionRoster,
    SessionStatus,
};
use mesh_providers::ProviderRegistry;
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::{begin_compact, reset_context};

/// 创建新会话的完整参数。
#[derive(Debug, Clone)]
pub struct CreateParams {
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub permission: Option<PermissionMode>,
    pub roster: Option<SessionRoster>,
}

impl SessionManager {
    pub(super) async fn insert_session(
        &self,
        params: CreateParams,
    ) -> Result<Session, SessionError> {
        let cwd = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref dir) = cwd {
            if !tokio::fs::metadata(dir)
                .await
                .is_ok_and(|meta| meta.is_dir())
            {
                return Err(SessionError::PathNotFound(dir.clone()));
            }
            if is_inside_data_dir(std::path::Path::new(dir), &self.engine.data_dir).await {
                return Err(SessionError::InvalidInput(
                    "工作目录不能指向或包含 MeshAgent 内部数据目录".into(),
                ));
            }
        }
        let (model, effort, fast, thinking, context_tier) = resolve_provider_model(
            &self.engine.providers,
            params.provider,
            params.model,
            params.effort,
            params.fast,
            params.thinking,
            params.context_tier,
        )
        .await?;
        let title = params
            .title
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        let roster = match params.roster {
            Some(r) => {
                crate::sessions::orchestration::validate_and_normalize_roster(
                    &self.engine.providers,
                    r,
                )
                .await?
            }
            None => SessionRoster::default(),
        };
        let now = now_ms();
        let session = Session {
            id: Uuid::new_v4().to_string(),
            title,
            provider: params.provider,
            model,
            effort,
            fast,
            thinking,
            context_tier,
            agent_profiles: None,
            handoff_after_seq: None,
            cwd,
            permission: params.permission.unwrap_or_default(),
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: None,
            worktree_branch: None,
            worktree_base_branch: None,
            roster_row_id: None,
            roster,
            archived: false,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            process_alive: false,
            created_at: now,
            updated_at: now,
        };
        engine::persist(&self.engine, &session).await?;
        engine::publish_session(&self.engine, &session).await?;
        Ok(session)
    }

    pub(super) async fn live_for(
        &self,
        session_id: &str,
    ) -> Result<Arc<LiveSession>, SessionError> {
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live);
        }
        // 不跨 SQLite I/O 持有全局 lives 锁，避免单次慢查询阻塞所有会话。
        let stored = self.stored_session(session_id).await?;
        let mut lives = self.lives.lock().await;
        Ok(Arc::clone(
            lives
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(LiveSession::new(stored))),
        ))
    }

    pub(super) async fn load_session(&self, session_id: &str) -> Result<Session, SessionError> {
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live.inner.lock().await.session.clone());
        }
        self.stored_session(session_id).await
    }

    pub(super) async fn stored_session(&self, session_id: &str) -> Result<Session, SessionError> {
        self.engine
            .store
            .get_session(session_id)
            .await
            .map_err(engine::map_store)?
            .ok_or_else(|| SessionError::NotFound(session_id.to_owned()))
    }

    pub(super) async fn mutate<F>(
        &self,
        session_id: &str,
        update: F,
    ) -> Result<Session, SessionError>
    where
        F: FnOnce(&mut Session),
    {
        let live = self.lives.lock().await.get(session_id).cloned();
        let session = if let Some(live) = live {
            let _action = live.action.lock().await;
            let session = {
                let mut state = live.inner.lock().await;
                update(&mut state.session);
                state.session.updated_at = now_ms();
                state.session.clone()
            };
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
            session
        } else {
            let mut session = self.stored_session(session_id).await?;
            update(&mut session);
            session.updated_at = now_ms();
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
            session
        };
        Ok(session)
    }

    #[cfg(test)]
    pub(super) async fn driver_of(
        &self,
        session_id: &str,
    ) -> Option<Arc<dyn mesh_providers::DriverSession>> {
        let lives = self.lives.lock().await;
        let live = lives.get(session_id)?;
        live.inner.lock().await.driver.clone()
    }
}

impl SessionManager {
    pub async fn respond_question(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
    ) -> Result<(), SessionError> {
        self.respond_question_as(session_id, question_id, answer, DecisionActor::Human)
            .await
    }

    pub async fn set_model(
        &self,
        session_id: &str,
        model: &str,
        effort: Option<String>,
        fast: Option<bool>,
        thinking: Option<bool>,
        context_tier: Option<String>,
    ) -> Result<Session, SessionError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(SessionError::InvalidInput("模型不能为空".into()));
        }
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let (current, driver) = {
            let state = live.inner.lock().await;
            (state.session.clone(), state.driver.clone())
        };
        let model_changed = current.model != model;
        let raw_fast = fast.unwrap_or(if model_changed { false } else { current.fast });
        let raw_thinking = thinking.unwrap_or(if model_changed {
            false
        } else {
            current.thinking
        });
        let raw_effort = match effort {
            Some(ref e) if e.trim().is_empty() => None,
            Some(e) => Some(e.trim().to_owned()),
            None if !model_changed => current.effort.clone(),
            None => None,
        };
        let raw_tier = match context_tier {
            Some(ref t) if t.trim().is_empty() => None,
            Some(t) => Some(t.trim().to_ascii_lowercase()),
            None if !model_changed => current.context_tier.clone(),
            None => None,
        };
        let (next_effort, next_fast, next_thinking, next_tier) =
            match self.engine.providers.probe_one(current.provider).await {
                Some(probe) => normalize_model_params(
                    &probe,
                    model,
                    raw_effort,
                    raw_fast,
                    raw_thinking,
                    raw_tier,
                    true,
                ),
                None => (raw_effort, raw_fast, raw_thinking, raw_tier),
            };
        let tier_changed = current.context_tier != next_tier;
        if let Some(driver) = driver {
            driver
                .set_model(
                    model,
                    next_effort.as_deref(),
                    next_fast,
                    next_thinking,
                    next_tier.as_deref(),
                )
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        let updated = {
            let mut state = live.inner.lock().await;
            state.session.model = model.to_owned();
            state.session.effort = next_effort;
            state.session.fast = next_fast;
            state.session.thinking = next_thinking;
            state.session.context_tier = next_tier;
            if model_changed || tier_changed {
                state.session.context_limit = 0;
            }
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &updated).await?;
        engine::publish_session(&self.engine, &updated).await?;
        Ok(updated)
    }

    pub async fn set_permission(
        &self,
        session_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let driver = live.inner.lock().await.driver.clone();
        if let Some(driver) = driver {
            driver
                .set_permission(permission)
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        let updated = {
            let mut state = live.inner.lock().await;
            state.session.permission = permission;
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &updated).await?;
        engine::publish_session(&self.engine, &updated).await?;
        Ok(updated)
    }

    pub async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<Session, SessionError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(SessionError::InvalidInput("标题不能为空".into()));
        }
        let title = title.to_owned();
        self.mutate(session_id, move |session| session.title = title)
            .await
    }

    pub async fn archive_session(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<Session, SessionError> {
        let live = self.lives.lock().await.get(session_id).cloned();
        let Some(live) = live else {
            return self
                .mutate(session_id, move |session| {
                    session.archived = archived;
                    if archived {
                        session.pinned_at = None;
                        session.unread = false;
                    }
                })
                .await;
        };
        let _action = live.action.lock().await;
        let session = {
            let mut state = live.inner.lock().await;
            state.session.archived = archived;
            if archived {
                state.session.pinned_at = None;
                state.session.unread = false;
                state.pending_questions.clear();
            }
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &session).await?;
        engine::publish_session(&self.engine, &session).await?;
        if archived {
            live.detach_if_idle_locked(&self.engine, None).await;
            let mut lives = self.lives.lock().await;
            let snapshot = {
                let st = live.inner.lock().await;
                let can_evict = st.session.archived
                    && st.driver.is_none()
                    && !is_busy(st.session.status)
                    && st.queue.is_empty();
                (can_evict, st.session.clone())
            };
            if snapshot.0 {
                lives.remove(session_id);
            }
            return Ok(snapshot.1);
        }
        Ok(session)
    }

    /// 置顶或取消置顶顶层未归档会话；不修改 `updated_at`，保持相对活跃时间真实准确。
    pub async fn pin_session(
        &self,
        session_id: &str,
        pinned: bool,
    ) -> Result<Session, SessionError> {
        let apply = |session: &mut Session| -> Result<(), SessionError> {
            if session.parent_id.is_some() {
                return Err(SessionError::InvalidInput("子会话不支持置顶".into()));
            }
            if session.archived {
                return Err(SessionError::Archived);
            }
            session.pinned_at = pinned.then(|| session.pinned_at.unwrap_or_else(now_ms));
            Ok(())
        };
        let live = self.lives.lock().await.get(session_id).cloned();
        let session = if let Some(live) = live {
            let _action = live.action.lock().await;
            let session = {
                let mut state = live.inner.lock().await;
                apply(&mut state.session)?;
                state.session.clone()
            };
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
            session
        } else {
            let mut session = self.stored_session(session_id).await?;
            apply(&mut session)?;
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
            session
        };
        Ok(session)
    }

    /// 将会话标记为已读（幂等，且不改 `updated_at`），跨端同步消除未读状态。
    pub async fn mark_session_read(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.lives.lock().await.get(session_id).cloned();
        let (session, changed) = if let Some(live) = live {
            let _action = live.action.lock().await;
            let (session, changed) = {
                let mut state = live.inner.lock().await;
                let changed = state.session.unread;
                state.session.unread = false;
                (state.session.clone(), changed)
            };
            (session, changed)
        } else {
            let mut session = self.stored_session(session_id).await?;
            let changed = session.unread;
            session.unread = false;
            (session, changed)
        };
        if changed {
            engine::persist(&self.engine, &session).await?;
            engine::publish_session(&self.engine, &session).await?;
        }
        Ok(session)
    }

    pub async fn compact_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            if state.pending_handoff.is_some() && state.session.external_id.is_none() {
                return Err(SessionError::InvalidInput(
                    "切换 Agent 后的首轮对话尚未发出，无需压缩上下文".into(),
                ));
            }
        }
        live.ensure_driver(&self.engine).await?;
        begin_compact(&self.engine, &live).await
    }

    pub async fn clear_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        reset_context(&self.engine, &live).await
    }

    /// 卸掉指定厂商当前处于空闲态的常驻驱动，使新修改的厂商级策略在下轮自动热重载生效。
    pub async fn reap_idle_provider(&self, provider: ProviderKind) -> usize {
        let lives: Vec<std::sync::Arc<LiveSession>> =
            self.lives.lock().await.values().cloned().collect();
        let mut count = 0;
        for live in lives {
            let matched = {
                let st = live.inner.lock().await;
                st.session.provider == provider && st.driver.is_some()
            };
            if matched && live.detach_if_idle(&self.engine, None).await {
                count += 1;
            }
        }
        count
    }
}

/// 探测厂商可用性并解析规范化后的 `(model, effort, fast, thinking, context_tier)`，供新建会话与切换 Agent 共享。
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_provider_model(
    providers: &ProviderRegistry,
    provider: ProviderKind,
    model: Option<String>,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
) -> Result<(String, Option<String>, bool, bool, Option<String>), SessionError> {
    let probe = providers
        .probe_one(provider)
        .await
        .ok_or_else(|| SessionError::Provider(format!("未注册厂商: {}", provider.as_str())))?;
    if !probe.available {
        return Err(SessionError::Provider(format!(
            "{} CLI 当前不可用，请先确认已安装",
            probe.label
        )));
    }
    let model_explicit = model
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let model = match model {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => probe
            .default_model
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
    };
    let (effort, fast, thinking, context_tier) = normalize_model_params(
        &probe,
        &model,
        effort,
        fast,
        thinking,
        context_tier,
        model_explicit,
    );
    Ok((model, effort, fast, thinking, context_tier))
}

/// 按目标模型的真实能力清单裁剪 `effort`/`fast`/`thinking`/`context_tier`，杜绝跨模型泄漏或落盘驱动不支持的参数。
pub(super) fn normalize_model_params(
    probe: &ProviderInfo,
    model: &str,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
    model_explicit: bool,
) -> (Option<String>, bool, bool, Option<String>) {
    let matched = probe.models.iter().find(|m| m.id == model);
    let cleaned_effort = effort
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty());
    let norm_effort = match matched {
        Some(info) => {
            if info.efforts.is_empty() {
                None
            } else if let Some(eff) = cleaned_effort
                && info.efforts.iter().any(|x| x == &eff)
            {
                Some(eff)
            } else {
                info.default_effort.clone()
            }
        }
        None => cleaned_effort,
    };
    let norm_fast = match matched {
        Some(info) if !info.supports_fast => false,
        _ => fast,
    };
    let norm_thinking = match matched {
        Some(info) if !info.supports_thinking => false,
        Some(info) if !model_explicit => thinking || info.default_thinking,
        _ => thinking,
    };
    let cleaned_tier = context_tier
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let norm_tier = match matched {
        Some(info) => {
            if info.context_tiers.is_empty() {
                None
            } else if let Some(tier) = cleaned_tier
                && info
                    .context_tiers
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&tier))
            {
                Some(tier)
            } else {
                info.default_context_tier.clone()
            }
        }
        None => cleaned_tier,
    };
    (norm_effort, norm_fast, norm_thinking, norm_tier)
}

/// 禁止任意会话将工作目录指向或包含 MeshAgent 内部数据目录（防止直接读取库与密钥文件）。
async fn is_inside_data_dir(cwd: &std::path::Path, data_dir: &std::path::Path) -> bool {
    let norm_cwd = tokio::fs::canonicalize(cwd)
        .await
        .unwrap_or_else(|_| cwd.components().collect());
    let norm_data = tokio::fs::canonicalize(data_dir)
        .await
        .unwrap_or_else(|_| data_dir.components().collect());
    norm_cwd.starts_with(&norm_data) || norm_data.starts_with(&norm_cwd)
}
