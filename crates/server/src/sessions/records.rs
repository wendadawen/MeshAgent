//! 会话落盘、内存装载与字段更新。

use std::path::Path;
use std::sync::Arc;

use mesh_protocol::{
    Event, PermissionMode, ProviderKind, Session, SessionStatus, SlashCommand,
    TerminalSessionCandidate,
};
use uuid::Uuid;

use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{LiveSession, is_busy, normalize_restarted};
use crate::sessions::manager::{SessionError, SessionManager};
use crate::sessions::terminal_sync;
use crate::sessions::turn::begin_compact;

impl SessionManager {
    pub(super) async fn insert_session(
        &self,
        provider: ProviderKind,
        model: Option<String>,
        cwd: String,
        title: Option<String>,
        permission: Option<PermissionMode>,
        external_id: Option<String>,
    ) -> Result<Session, SessionError> {
        if !tokio::fs::metadata(&cwd)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return Err(SessionError::InvalidInput(format!("工作目录不存在: {cwd}")));
        }
        let driver =
            self.engine.providers.get(provider).ok_or_else(|| {
                SessionError::Provider(format!("未注册厂商: {}", provider.as_str()))
            })?;
        let model = match model {
            Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
            _ => driver
                .probe()
                .await
                .default_model
                .unwrap_or_else(|| "default".to_owned()),
        };
        let title = match title {
            Some(value) if !value.trim().is_empty() => value,
            _ => Path::new(&cwd)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or("新会话")
                .to_owned(),
        };
        let now = now_ms();
        let session = Session {
            id: Uuid::new_v4().to_string(),
            title,
            provider,
            model,
            cwd,
            permission: permission.unwrap_or_default(),
            status: SessionStatus::Idle,
            external_id,
            parent_id: None,
            archived: false,
            context_used: None,
            context_limit: None,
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

    pub async fn list_terminal_sessions(
        &self,
        provider: ProviderKind,
    ) -> Result<Vec<TerminalSessionCandidate>, SessionError> {
        terminal_sync::scan_terminal_sessions(&self.engine.providers, provider).await
    }

    pub async fn import_terminal_session(
        &self,
        provider: ProviderKind,
        external_id: String,
        cwd: String,
        title: Option<String>,
    ) -> Result<Session, SessionError> {
        if external_id.trim().is_empty() {
            return Err(SessionError::InvalidInput("终端会话 ID 不能为空".into()));
        }
        let title = title.or_else(|| Some(format!("终端会话 {external_id}")));
        self.insert_session(provider, None, cwd, title, None, Some(external_id))
            .await
    }

    pub async fn get_resume_command(&self, session_id: &str) -> Result<String, SessionError> {
        let session = self.load_session(session_id).await?;
        let external_id = session
            .external_id
            .ok_or_else(|| SessionError::InvalidInput("会话尚未绑定终端会话".into()))?;
        terminal_sync::resume_command(
            &self.engine.providers,
            session.provider,
            &external_id,
            &session.cwd,
        )
    }
}
