//! 第 6 期 Cursor 风格 `/side` 旁路对话：依附主会话持久化、跨端同步、并行不打断、自动继承上下文快照。

use std::sync::Arc;

use mesh_protocol::{PermissionMode, Session, SessionRoster, SessionStatus};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;

impl SessionManager {
    async fn side_lock_for(&self, main_session_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.side_locks.lock().await;
        Arc::clone(
            guard
                .entry(main_session_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// 返回指定主会话下全部未归档的活跃旁路会话 ID（供归档/重置时同步回收工作区资源）。
    pub async fn active_side_ids_of(&self, main_session_id: &str) -> Vec<String> {
        let Ok(all) = self.engine.store.list_sessions(false, None).await else {
            return Vec::new();
        };
        all.into_iter()
            .filter(|s| s.side_of.as_deref() == Some(main_session_id) && !s.archived)
            .map(|s| s.id)
            .collect()
    }

    /// 打开或新建主会话的 `/side` 旁路对话；`reset = true` 时强制停掉并归档旧旁路后按最新上下文重开。
    /// `force_ask = true` 时（非管理员 Link）强制钳位为 `Ask` 权限，防止通过旁路+转正越权复制 `Auto` 会话。
    pub async fn open_side_session(
        &self,
        main_session_id: &str,
        reset: bool,
        force_ask: bool,
    ) -> Result<Session, SessionError> {
        let gate = self.side_lock_for(main_session_id).await;
        let _guard = gate.lock().await;

        let main = self.load_session(main_session_id).await?;
        if main.archived {
            return Err(SessionError::Archived);
        }
        if main.side_of.is_some() || main.parent_id.is_some() {
            return Err(SessionError::InvalidInput(
                "仅顶层主会话允许开启旁路对话".into(),
            ));
        }

        let all = self
            .engine
            .store
            .list_sessions(false, None)
            .await
            .map_err(engine::map_store)?;
        let existing: Vec<Session> = all
            .into_iter()
            .filter(|s| s.side_of.as_deref() == Some(main_session_id) && !s.archived)
            .collect();

        if let Some(prev) = existing.first() {
            if !reset {
                // 优先返回内存运行态，避免将正在运行中的 `process_alive` 覆写为 false。
                return self.load_session(&prev.id).await;
            }
            for old in &existing {
                self.stop_and_archive_session(&old.id).await?;
            }
        }

        let snapshot = handoff::build_side_context(&self.engine, main_session_id).await?;
        // 跨异步快照构建后二次确认主会话未被并发归档，避免在已归档主会话下留下孤儿旁路。
        let main = self.load_session(main_session_id).await?;
        if main.archived {
            return Err(SessionError::Archived);
        }

        let now = now_ms();
        let title = if main.title.trim().is_empty() {
            "旁路对话".to_owned()
        } else {
            format!("旁路 · {}", main.title.trim())
        };
        let permission = if force_ask {
            PermissionMode::Ask
        } else {
            main.permission
        };
        let side = Session {
            id: Uuid::new_v4().to_string(),
            title,
            provider: main.provider,
            model: main.model.clone(),
            effort: main.effort.clone(),
            fast: main.fast,
            thinking: main.thinking,
            cwd: main.cwd.clone(),
            permission,
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: None,
            side_of: Some(main.id.clone()),
            worktree_branch: None,
            worktree_base_branch: None,
            roster_row_id: None,
            roster: SessionRoster::default(),
            archived: false,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: main.context_limit,
            process_alive: false,
            created_at: now,
            updated_at: now,
        };
        engine::persist(&self.engine, &side).await?;
        engine::publish_session(&self.engine, &side).await?;

        // 预挂载主会话上下文快照，使旁路首条消息自动知晓主会话当前进度，无需用户重复说明。
        let live = Arc::new(LiveSession::new(side.clone()));
        {
            let mut st = live.inner.lock().await;
            st.pending_handoff = Some(snapshot);
            st.handoff_checked = true;
        }
        self.lives.lock().await.insert(side.id.clone(), live);
        Ok(side)
    }

    /// 将未归档的旁路对话转正为独立顶层会话（统一经 `live_for` + `live.action` 锁防并发覆写）。
    pub async fn promote_side_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let session = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.session.side_of.is_none() {
                return Err(SessionError::InvalidInput("该会话不是旁路对话".into()));
            }
            state.session.side_of = None;
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &session).await?;
        engine::publish_session(&self.engine, &session).await?;
        Ok(session)
    }

    /// 归档主会话时联动停掉并归档其所有未归档旁路对话，避免残留运行中或空闲 CLI 进程。
    pub(super) async fn archive_side_sessions_of(&self, main_session_id: &str) {
        let gate = self.side_lock_for(main_session_id).await;
        let _guard = gate.lock().await;
        let ids = self.active_side_ids_of(main_session_id).await;
        for sid in ids {
            let _ = self.stop_and_archive_session(&sid).await;
        }
    }
}

#[allow(dead_code)]
fn _assert_send_sync(_: &Mutex<Engine>) {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mesh_protocol::{PermissionMode, ProviderKind};
    use mesh_providers::{MockDriver, ProviderRegistry};

    use crate::sessions::CreateSessionParams;
    use crate::sessions::manager::SessionManager;
    use crate::storage::SqliteStore;

    async fn make_manager() -> Result<SessionManager, Box<dyn std::error::Error>> {
        let store = Arc::new(SqliteStore::open_in_memory().await?);
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(MockDriver::new()));
        let dir = std::env::temp_dir().join(format!("mesh-side-test-{}", uuid::Uuid::new_v4()));
        Ok(SessionManager::new(store, Arc::new(providers), dir))
    }

    #[tokio::test]
    async fn side_session_reopens_resets_promotes_clamps_and_cascades_archive()
    -> Result<(), Box<dyn std::error::Error>> {
        let mgr = make_manager().await?;
        let main = mgr
            .create_session(CreateSessionParams {
                provider: ProviderKind::Mock,
                model: Some("mock-default".into()),
                effort: None,
                fast: false,
                thinking: false,
                cwd: None,
                title: Some("主任务".into()),
                permission: Some(PermissionMode::Auto),
                roster: None,
            })
            .await?;

        // 非管理员开启旁路时强制钳位为 Ask，禁止复制 Auto 权限。
        let side1 = mgr.open_side_session(&main.id, false, true).await?;
        assert_eq!(side1.side_of.as_deref(), Some(main.id.as_str()));
        assert_eq!(side1.permission, PermissionMode::Ask);
        assert_eq!(side1.title, "旁路 · 主任务");

        // 并发再次打开（reset=false）复用同一个旁路会话。
        let (r1, r2) = tokio::join!(
            mgr.open_side_session(&main.id, false, false),
            mgr.open_side_session(&main.id, false, false),
        );
        assert_eq!(r1?.id, side1.id);
        assert_eq!(r2?.id, side1.id);

        // 禁止在旁路内部再开旁路。
        assert!(
            mgr.open_side_session(&side1.id, false, false)
                .await
                .is_err()
        );

        // reset=true 停止并归档旧旁路并新建；已归档旁路禁止转正。
        let side2 = mgr.open_side_session(&main.id, true, false).await?;
        assert_ne!(side2.id, side1.id);
        assert!(mgr.get_session(&side1.id).await?.archived);
        assert!(mgr.promote_side_session(&side1.id).await.is_err());

        // 旁路不支持置顶。
        assert!(mgr.pin_session(&side2.id, true).await.is_err());

        // 转正后成为独立顶层会话，不再依附主会话。
        let promoted = mgr.promote_side_session(&side2.id).await?;
        assert!(promoted.side_of.is_none());

        // 再开一个旁路，验证主会话归档时级联归档。
        let side3 = mgr.open_side_session(&main.id, false, false).await?;
        mgr.archive_session(&main.id, true).await?;
        assert!(mgr.get_session(&side3.id).await?.archived);
        assert!(!mgr.get_session(&promoted.id).await?.archived);
        Ok(())
    }
}
