//! 会话落盘、内存装载与字段更新。

use std::path::Path;
use std::sync::Arc;

use mesh_protocol::{Event, PermissionMode, ProviderKind, Session, SessionStatus, SlashCommand};
use uuid::Uuid;

use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{LiveSession, is_busy, normalize_restarted};
use crate::sessions::manager::{SessionError, SessionManager};
use crate::sessions::turn::{begin_compact, reset_context};

pub(super) struct CreateParams {
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub permission: Option<PermissionMode>,
}

impl SessionManager {
    pub(super) async fn insert_session(&self, params: CreateParams) -> Result<Session, SessionError> {
        let cwd = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref dir) = cwd
            && !tokio::fs::metadata(dir)
                .await
                .is_ok_and(|meta| meta.is_dir())
        {
            return Err(SessionError::InvalidInput(format!("工作目录不存在: {dir}")));
        }
        let driver = self.engine.providers.get(params.provider).ok_or_else(|| {
            SessionError::Provider(format!("未注册厂商: {}", params.provider.as_str()))
        })?;
        let probe = driver.probe().await;
        let model = match params.model {
            Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
            _ => probe.default_model.unwrap_or_else(|| "default".to_owned()),
        };
        let matched = probe.models.iter().find(|m| m.id == model);
        let effort = params
            .effort
            .filter(|e| !e.trim().is_empty())
            .or_else(|| matched.and_then(|m| m.default_effort.clone()));
        let context_limit = matched.and_then(|m| m.context_limit);
        let title = match params.title {
            Some(value) if !value.trim().is_empty() => value,
            _ => cwd
                .as_deref()
                .and_then(|dir| Path::new(dir).file_name().and_then(|name| name.to_str()))
                .filter(|name| !name.is_empty())
                .unwrap_or("新会话")
                .to_owned(),
        };
        let now = now_ms();
        let session = Session {
            id: Uuid::new_v4().to_string(),
            title,
            provider: params.provider,
            model,
            effort,
            fast: params.fast,
            cwd,
            permission: params.permission.unwrap_or_default(),
            status: SessionStatus::Idle,
            account_id: None,
            external_id: None,
            parent_id: None,
            worktree_branch: None,
            roster_row_id: None,
            archived: false,
            context_used: None,
            context_limit,
            created_at: now,
            updated_at: now,
        };
        engine::persist(&self.engine, &session).await?;
        self.emit_session(&session).await?;
        Ok(session)
    }

    pub(super) async fn live_for(
        &self,
        session_id: &str,
    ) -> Result<Arc<LiveSession>, SessionError> {
        let mut lives = self.lives.lock().await;
        if let Some(live) = lives.get(session_id).cloned() {
            return Ok(live);
        }
        let stored = self
            .engine
            .store
            .get_session(session_id)
            .await
            .map_err(engine::map_store)?
            .ok_or_else(|| SessionError::NotFound(session_id.to_owned()))?;
        let restarted = is_busy(stored.status);
        let session = normalize_restarted(stored);
        if restarted {
            engine::persist(&self.engine, &session).await?;
        }
        let live = Arc::new(LiveSession::new(session));
        lives.insert(session_id.to_owned(), Arc::clone(&live));
        Ok(live)
    }

    pub(super) async fn load_session(&self, session_id: &str) -> Result<Session, SessionError> {
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live.inner.lock().await.session.clone());
        }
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
        let session = if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            let mut state = live.inner.lock().await;
            update(&mut state.session);
            state.session.updated_at = now_ms();
            state.session.clone()
        } else {
            let mut session = self
                .engine
                .store
                .get_session(session_id)
                .await
                .map_err(engine::map_store)?
                .ok_or_else(|| SessionError::NotFound(session_id.to_owned()))?;
            update(&mut session);
            session.updated_at = now_ms();
            session
        };
        engine::persist(&self.engine, &session).await?;
        self.emit_session(&session).await?;
        Ok(session)
    }

    pub(super) async fn emit_session(&self, session: &Session) -> Result<(), SessionError> {
        engine::publish(
            &self.engine,
            Some(&session.id),
            Event::SessionUpdated {
                session: Box::new(session.clone()),
            },
        )
        .await?;
        Ok(())
    }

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
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(SessionError::InvalidInput("回答不能为空".into()));
        }
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            if !state
                .pending_questions
                .iter()
                .any(|item| item.id == question_id)
            {
                return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
            }
            state.driver.clone()
        };
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        driver
            .respond_question(question_id, answer)
            .await
            .map_err(|err| SessionError::Provider(err.to_string()))?;
        let session = {
            let mut state = live.inner.lock().await;
            state
                .pending_questions
                .retain(|item| item.id != question_id);
            state.flush_wait_if_clear();
            if state.pending.is_empty() && state.pending_questions.is_empty() {
                state.session.status = SessionStatus::Running;
            }
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &session).await?;
        let sid = session.id.clone();
        engine::publish(
            &self.engine,
            Some(&sid),
            Event::QuestionResolved {
                question_id: question_id.to_owned(),
                answer: answer.to_owned(),
                resolved_by: mesh_protocol::DecisionActor::Human,
            },
        )
        .await?;
        self.emit_session(&session).await
    }

    pub async fn set_model(
        &self,
        session_id: &str,
        model: &str,
        effort: Option<String>,
        fast: Option<bool>,
    ) -> Result<Session, SessionError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(SessionError::InvalidInput("模型不能为空".into()));
        }
        let current = self.load_session(session_id).await?;
        let next_fast = fast.unwrap_or(current.fast);
        let next_effort = effort
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .or_else(|| {
                if current.model == model {
                    current.effort.clone()
                } else {
                    None
                }
            });
        let next_limit = if let Some(driver) = self.engine.providers.get(current.provider) {
            driver
                .probe()
                .await
                .models
                .into_iter()
                .find(|m| m.id == model)
                .and_then(|m| m.context_limit)
        } else {
            None
        };
        if let Some(driver) = self.driver_of(session_id).await {
            driver
                .set_model(model, next_effort.as_deref(), next_fast)
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        let changed =
            current.model != model || current.effort != next_effort || current.fast != next_fast;
        let was_idle = !is_busy(current.status);
        let model_owned = model.to_owned();
        let eff_for_save = next_effort.clone();
        let session = self
            .mutate(session_id, move |session| {
                session.model = model_owned;
                session.effort = eff_for_save;
                session.fast = next_fast;
                if next_limit.is_some() {
                    session.context_limit = next_limit;
                }
            })
            .await?;
        if changed && was_idle {
            engine::publish(
                &self.engine,
                Some(session_id),
                Event::ModelChanged {
                    model: model.to_owned(),
                    effort: next_effort,
                    fast: next_fast,
                },
            )
            .await?;
        }
        Ok(session)
    }

    pub async fn set_permission(
        &self,
        session_id: &str,
        permission: PermissionMode,
    ) -> Result<Session, SessionError> {
        if let Some(driver) = self.driver_of(session_id).await {
            driver
                .set_permission(permission)
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        self.mutate(session_id, move |session| session.permission = permission)
            .await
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
        let session = self
            .mutate(session_id, move |session| {
                session.archived = archived;
                if archived {
                    if matches!(session.status, SessionStatus::Idle | SessionStatus::Error) {
                        session.status = SessionStatus::Archived;
                    }
                } else if session.status == SessionStatus::Archived {
                    session.status = SessionStatus::Idle;
                }
            })
            .await?;
        if archived && let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            live.detach_if_idle(None).await;
        }
        Ok(session)
    }

    pub async fn compact_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::InvalidInput("会话已归档".into()));
            }
            if is_busy(state.session.status) {
                return Err(SessionError::InvalidInput("会话正忙，请等本轮完成后再压缩".into()));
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

    pub async fn list_slash_commands(
        &self,
        session_id: &str,
    ) -> Result<Vec<SlashCommand>, SessionError> {
        let session = self.load_session(session_id).await?;
        let driver = self.engine.providers.get(session.provider).ok_or_else(|| {
            SessionError::Provider(format!("未注册厂商: {}", session.provider.as_str()))
        })?;
        Ok(driver.slash_commands())
    }
}
