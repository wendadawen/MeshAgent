//! 会话落盘、内存装载与字段更新。

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{
    ModelInfo, ModelSelection, PermissionMode, ProviderInfo, ProviderKind, Session, SessionStatus,
};
use mesh_providers::ProviderRegistry;
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::begin_compact;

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
}

impl SessionManager {
    /// 浏览目录不等于能用它启动 Agent。预选和实际创建都按真实路径校验，并返回规范化绝对路径。
    pub(crate) async fn validate_project_dir(&self, dir: &str) -> Result<String, SessionError> {
        let path = tokio::fs::canonicalize(dir)
            .await
            .map_err(|_| SessionError::PathNotFound(dir.into()))?;
        if !tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return Err(SessionError::PathNotFound(dir.into()));
        }
        let data = tokio::fs::canonicalize(&self.engine.data_dir)
            .await
            .unwrap_or_else(|_| self.engine.data_dir.components().collect());
        if path.starts_with(&data) || data.starts_with(&path) {
            return Err(SessionError::InvalidInput(
                "工作目录不能指向或包含 MeshAgent 内部数据目录".into(),
            ));
        }
        Ok(path.to_string_lossy().into_owned())
    }

    pub async fn create_session(&self, params: CreateParams) -> Result<Session, SessionError> {
        let cwd = match params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(dir) => Some(self.validate_project_dir(dir).await?),
            None => None,
        };
        let ResolvedModel {
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } = resolve_provider_model(
            &self.engine.providers,
            params.provider,
            ModelSelection {
                model: params.model,
                effort: params.effort,
                fast: params.fast,
                thinking: params.thinking,
                context_tier: params.context_tier,
            },
        )
        .await?;
        let title = params
            .title
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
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
            agent_models: BTreeMap::new(),
            cwd,
            permission: params.permission.unwrap_or_default(),
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: None,
            archived: false,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: false,
            created_at: now,
            updated_at: now,
        };
        engine::persist_and_publish(&self.engine, &session).await?;
        Ok(self.engine.enrich(session).await)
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

    pub(super) async fn stored_session(&self, session_id: &str) -> Result<Session, SessionError> {
        self.engine
            .store
            .get_session(session_id)
            .await
            .map_err(engine::map_store)?
            .ok_or_else(|| SessionError::NotFound(session_id.to_owned()))
    }

    async fn try_mutate<F>(
        &self,
        session_id: &str,
        touch_updated_at: bool,
        update: F,
    ) -> Result<Session, SessionError>
    where
        F: FnOnce(&mut Session) -> Result<(), SessionError>,
    {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let (rev, session) = {
            let mut state = live.inner.lock().await;
            update(&mut state.session)?;
            if touch_updated_at {
                state.session.updated_at = now_ms();
            }
            state.snapshot()
        };
        live.persist_snapshot(&self.engine, rev, &session, None)
            .await?;
        Ok(self.engine.enrich(session).await)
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
        let provider_kind = live.inner.lock().await.session.provider;
        // 厂商模型探测可能启动外部 CLI，必须在获取 `live.action` 锁前执行，避免阻塞会话流式刷盘与交互。
        let probed = self.engine.providers.probe_one(provider_kind).await;
        let _action = live.action.lock().await;
        let (current, driver, applied_auto_compact) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            (
                state.session.clone(),
                state.driver.clone(),
                state.applied_auto_compact.clone(),
            )
        };
        let probed = if current.provider == provider_kind {
            probed
        } else {
            self.engine.providers.probe_one(current.provider).await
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
        let (next_effort, next_fast, next_thinking, next_tier) = match probed {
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
        let window_reset = model_changed || tier_changed;
        let next_auto_compact = self
            .engine
            .resolved_auto_compact_for(
                current.provider,
                if window_reset {
                    0
                } else {
                    current.context_limit
                },
            )
            .await;
        let detach_for_auto_compact = window_reset
            && !is_busy(current.status)
            && driver.is_some()
            && applied_auto_compact != next_auto_compact;
        if !detach_for_auto_compact && let Some(driver) = driver {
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
        let (rev, updated) = {
            let mut state = live.inner.lock().await;
            state.session.model = model.to_owned();
            state.session.effort = next_effort;
            state.session.fast = next_fast;
            state.session.thinking = next_thinking;
            state.session.context_tier = next_tier;
            if window_reset {
                state.session.context_limit = 0;
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.reset_context_on_finish = true;
                }
            }
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        if detach_for_auto_compact {
            live.detach_if_idle_locked(&self.engine, None).await;
        }
        live.persist_snapshot(&self.engine, rev, &updated, None)
            .await?;
        let session = live.inner.lock().await.session.clone();
        Ok(self.engine.enrich(session).await)
    }

    pub async fn set_permission(
        &self,
        session_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            state.driver.clone()
        };
        if let Some(driver) = driver {
            driver
                .set_permission(permission)
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        let (rev, updated) = {
            let mut state = live.inner.lock().await;
            state.session.permission = permission;
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        live.persist_snapshot(&self.engine, rev, &updated, None)
            .await?;
        Ok(self.engine.enrich(updated).await)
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
        self.try_mutate(session_id, true, move |session| {
            session.title = title;
            Ok(())
        })
        .await
    }

    /// 单次 `live.action` 锁内校验顶层空闲态与目录后卸载驱动并原子切换 `cwd`（清空旧 `external_id`）。
    pub async fn set_session_cwd(
        &self,
        session_id: &str,
        cwd: String,
    ) -> Result<Session, SessionError> {
        let canonical = self.validate_project_dir(&cwd).await?;
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        {
            let state = live.inner.lock().await;
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "子会话不能单独切换工作目录".into(),
                ));
            }
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if !state.can_detach_driver() {
                return Err(SessionError::Busy);
            }
            if state.session.cwd.as_deref() == Some(canonical.as_str()) {
                return Ok(self.engine.enrich(state.session.clone()).await);
            }
        }
        live.detach_if_idle_locked(&self.engine, None).await;
        let (rev, updated) = {
            let mut state = live.inner.lock().await;
            state.session.cwd = Some(canonical);
            state.session.external_id = None;
            state.session.context_used = None;
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        live.persist_snapshot(&self.engine, rev, &updated, None)
            .await?;
        Ok(self.engine.enrich(updated).await)
    }

    pub async fn pin_session(
        &self,
        session_id: &str,
        pinned: bool,
    ) -> Result<Session, SessionError> {
        self.try_mutate(session_id, false, move |session| {
            if session.parent_id.is_some() {
                return Err(SessionError::InvalidInput("子会话不支持置顶".into()));
            }
            if session.archived {
                return Err(SessionError::Archived);
            }
            session.pinned_at = pinned.then(|| session.pinned_at.unwrap_or_else(now_ms));
            Ok(())
        })
        .await
    }

    /// 将会话标记为已读（幂等，且不改 `updated_at`），跨端同步消除未读状态；无需占 `live.action` 避免与流式/启动争锁。
    pub async fn mark_session_read(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let (rev, session) = {
            let mut state = live.inner.lock().await;
            if !state.session.unread {
                let s = state.session.clone();
                drop(state);
                return Ok(self.engine.enrich(s).await);
            }
            state.session.unread = false;
            state.snapshot()
        };
        live.persist_snapshot(&self.engine, rev, &session, None)
            .await?;
        Ok(self.engine.enrich(session).await)
    }

    pub async fn compact_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let provider = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            state.session.provider
        };
        // 先于启动驱动与落盘回合校验能力，避免对不支持原生压缩的厂商制造假失败回合。
        let native_compact = self
            .engine
            .providers
            .probe_one(provider)
            .await
            .is_some_and(|info| info.native_compact);
        if !native_compact {
            return Err(SessionError::InvalidInput(format!(
                "{} 不支持原生上下文压缩",
                provider.as_str()
            )));
        }
        live.ensure_driver(&self.engine).await?;
        begin_compact(&self.engine, &live).await
    }

    /// 卸掉指定厂商当前处于空闲态的常驻驱动，使新修改的厂商级策略在下轮自动热重载生效。
    pub async fn reap_idle_provider(&self, provider: ProviderKind) -> usize {
        let lives: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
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

/// 经厂商能力裁剪后的最终模型参数（`model` 必为非空具体模型 ID）。
pub(super) struct ResolvedModel {
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

/// 探测厂商可用性并解析规范化后的模型参数，供新建会话与切换 Agent 共享。
pub(super) async fn resolve_provider_model(
    providers: &ProviderRegistry,
    provider: ProviderKind,
    selection: ModelSelection,
) -> Result<ResolvedModel, SessionError> {
    let ModelSelection {
        model,
        effort,
        fast,
        thinking,
        context_tier,
    } = selection;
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
    Ok(ResolvedModel {
        model,
        effort,
        fast,
        thinking,
        context_tier,
    })
}

/// 按目标模型真实能力裁剪 `effort`/`fast`/`thinking`/`context_tier`（建会话、切模型与协作派工共用唯一规则）。
pub fn normalize_model_options(
    info: &ModelInfo,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
    model_explicit: bool,
) -> (Option<String>, bool, bool, Option<String>) {
    let cleaned_effort = effort
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty());
    let norm_effort = if info.efforts.is_empty() {
        None
    } else if let Some(eff) = cleaned_effort
        && info.efforts.iter().any(|x| x == &eff)
    {
        Some(eff)
    } else {
        info.default_effort.clone()
    };
    let norm_fast = info.supports_fast && fast;
    let norm_thinking = if !info.supports_thinking {
        false
    } else if !model_explicit {
        thinking || info.default_thinking
    } else {
        thinking
    };
    let cleaned_tier = context_tier
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let norm_tier = if info.context_tiers.is_empty() {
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
    };
    (norm_effort, norm_fast, norm_thinking, norm_tier)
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
    if let Some(info) = probe.models.iter().find(|m| m.id == model) {
        return normalize_model_options(info, effort, fast, thinking, context_tier, model_explicit);
    }
    let cleaned_effort = effort
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty());
    let cleaned_tier = context_tier
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    (cleaned_effort, fast, thinking, cleaned_tier)
}
