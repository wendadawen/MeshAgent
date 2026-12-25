//! 会话落盘、内存装载与字段更新。

mod model;

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{ModelSelection, PermissionMode, ProviderKind, Session, SessionStatus};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine;
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::turn::begin_compact;
use crate::util::now_ms;

pub use model::normalize_model_options;
pub(in crate::sessions) use model::{
    ResolvedModel, normalize_model_params, resolve_provider_model,
};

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
            pending_summary: None,
            created_at: now,
            updated_at: now,
        };
        engine::persist_and_publish(&self.engine, &session).await?;
        Ok(self.engine.enrich(session).await)
    }

    pub(in crate::sessions) async fn live_for(
        &self,
        session_id: &str,
    ) -> Result<Arc<LiveSession>, SessionError> {
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live);
        }
        // 不跨 SQLite I/O 持有全局 lives 锁，避免单次慢查询阻塞所有会话。
        let stored = self.stored_session(session_id).await?;
        let candidate = Arc::new(LiveSession::new(stored));
        // 预持 candidate.action 入表后再复核持久化状态，防止加载期间并发归档并驱逐后发生 TOCTOU 复活。
        let _init_action = candidate.action.lock().await;
        {
            let mut lives = self.lives.lock().await;
            if let Some(existing) = lives.get(session_id) {
                return Ok(Arc::clone(existing));
            }
            lives.insert(session_id.to_owned(), Arc::clone(&candidate));
        }
        match self.stored_session(session_id).await {
            Ok(latest) => {
                candidate.inner.lock().await.refresh_from_stored(latest);
            }
            Err(err) => {
                let mut lives = self.lives.lock().await;
                if lives
                    .get(session_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &candidate))
                {
                    lives.remove(session_id);
                }
                return Err(err);
            }
        }
        drop(_init_action);
        Ok(candidate)
    }

    pub(in crate::sessions) async fn stored_session(
        &self,
        session_id: &str,
    ) -> Result<Session, SessionError> {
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
    pub(in crate::sessions) async fn driver_of(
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
        // 厂商模型探测可能启动外部 CLI，必须在获取 `live.action` 锁前执行；并发切厂商时释放锁重探。
        let mut probed_provider = live.inner.lock().await.session.provider;
        let mut probed = self.engine.providers.probe_one(probed_provider).await;
        let (_action, current) = loop {
            let action = live.action.lock().await;
            let current = {
                let state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                state.session.clone()
            };
            if current.provider == probed_provider {
                break (action, current);
            }
            drop(action);
            probed_provider = current.provider;
            probed = self.engine.providers.probe_one(probed_provider).await;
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
        self.apply_model_locked(
            &live,
            ResolvedModel {
                model: model.to_owned(),
                effort: next_effort,
                fast: next_fast,
                thinking: next_thinking,
                context_tier: next_tier,
            },
        )
        .await
    }

    pub async fn set_permission(
        &self,
        session_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        const MAX_SYNC_RETRIES: usize = 4;
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let mut synced_gen: Option<u64> = None;
        let mut committed = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let sync_target = {
                let mut state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                match state.driver.clone() {
                    // 无存活驱动或已同步当前代际：在单次 inner 锁内提交权限并拍快照，消除与冷启动的双锁竞态。
                    None => {
                        state.session.permission = permission;
                        state.session.updated_at = now_ms();
                        committed = Some(state.snapshot());
                        break;
                    }
                    Some(_) if synced_gen == Some(state.driver_gen) => {
                        state.session.permission = permission;
                        state.session.updated_at = now_ms();
                        committed = Some(state.snapshot());
                        break;
                    }
                    Some(driver) => (driver, state.driver_gen),
                }
            };
            if let Err(err) = sync_target.0.set_permission(permission).await {
                if live.inner.lock().await.driver_gen != sync_target.1 {
                    continue;
                }
                return Err(SessionError::Provider(err.to_string()));
            }
            synced_gen = Some(sync_target.1);
        }
        let Some((rev, updated)) = committed else {
            return Err(SessionError::Provider("驱动持续重建，未能同步权限".into()));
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
        live.touch().await;
        // 能力探测可能拉起外部 CLI，在获取 `live.action` 前完成，避免阻塞会话交互与流式刷盘。
        let mut probed_provider = live.inner.lock().await.session.provider;
        let mut probed_info = self.engine.providers.probe_one(probed_provider).await;
        let _action = loop {
            let action = live.action.lock().await;
            let current_provider = {
                let state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                if is_busy(state.session.status) {
                    return Err(SessionError::Busy);
                }
                state.session.provider
            };
            if current_provider == probed_provider {
                break action;
            }
            drop(action);
            probed_provider = current_provider;
            probed_info = self.engine.providers.probe_one(probed_provider).await;
        };
        // 先于启动驱动与落盘回合校验能力，避免对不支持原生压缩的厂商制造假失败回合。
        if !probed_info.is_some_and(|info| info.native_compact) {
            return Err(SessionError::InvalidInput(format!(
                "{} 不支持原生上下文压缩",
                probed_provider.as_str()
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
            if matched && live.try_detach_if_idle(&self.engine).await {
                count += 1;
            }
        }
        count
    }
}
