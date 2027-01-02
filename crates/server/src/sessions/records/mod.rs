//! 会话落盘、内存装载与字段更新。

mod model;
mod permission;
mod validate;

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
use model::validate_optional_cli_token;
pub(in crate::sessions) use model::{
    ResolvedModel, normalize_model_params, resolve_provider_model,
};
pub(crate) use validate::is_unsafe_display_char;
pub use validate::{MAX_SESSION_TITLE_CHARS, reject_system_dir};
pub(in crate::sessions) use validate::{
    bounded_not_found, load_pending_deferred_questions, validate_session_id, validate_session_title,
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

/// 一次用户输入的排序推进。
pub(in crate::sessions) struct UserBump<'a> {
    _guard: Option<tokio::sync::MutexGuard<'a, ()>>,
    pub(in crate::sessions) pinned_at: Option<i64>,
    now: i64,
}

impl SessionManager {
    /// 浏览目录不等于能用它启动 Agent。预选和实际创建都按真实路径校验，并返回规范化绝对路径。
    pub(crate) async fn validate_project_dir(&self, dir: &str) -> Result<String, SessionError> {
        if dir.contains('\0') {
            return Err(SessionError::InvalidInput("工作目录不能包含空字符".into()));
        }
        let path = tokio::fs::canonicalize(dir)
            .await
            .map_err(|_| SessionError::PathNotFound(dir.into()))?;
        if !tokio::fs::metadata(&path)
            .await
            .is_ok_and(|meta| meta.is_dir())
        {
            return Err(SessionError::PathNotFound(dir.into()));
        }
        validate::reject_system_dir(&path).map_err(SessionError::InvalidInput)?;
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
        let title = match params.title {
            Some(value) => validate_session_title(&value)?,
            None => String::new(),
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
            active_bg_tasks: 0,
            running_commands: 0,
            pending_summary: None,
            created_at: now,
            updated_at: now,
            last_user_message_at: now,
        };
        engine::persist_and_publish(&self.engine, &session).await?;
        Ok(self.engine.enrich(session).await)
    }

    /// 用户主动发来内容（消息或回答）时把会话顶到最前；置顶会话同时顶到置顶区首位。
    /// 返回值须持有到写入完成，防止与手动重排交错。
    pub(in crate::sessions) async fn begin_user_bump(
        &self,
        live: &crate::sessions::live::LiveSession,
    ) -> UserBump<'_> {
        let (id, is_top_level, pinned_at) = {
            let session = &live.inner.lock().await.session;
            (
                session.id.clone(),
                session.parent_id.is_none(),
                session.pinned_at,
            )
        };
        let guard = if pinned_at.is_some() {
            Some(self.reorder_pin_lock.lock().await)
        } else {
            None
        };
        let now = crate::util::now_ms();
        let pinned_at = if is_top_level {
            self.resolve_user_message_pinned_at(&id, pinned_at, now)
                .await
        } else {
            None
        };
        UserBump {
            _guard: guard,
            pinned_at,
            now,
        }
    }

    /// 计算顶层已置顶会话在用户主动发消息后的新 `pinned_at`（已在首位则保持不变，否则上浮到首位）。
    async fn resolve_user_message_pinned_at(
        &self,
        session_id: &str,
        current_pinned_at: Option<i64>,
        now: i64,
    ) -> Option<i64> {
        let cur = current_pinned_at?;
        let max_other = self
            .engine
            .store
            .max_other_pinned_at(session_id)
            .await
            .unwrap_or(0);
        if cur > max_other {
            Some(cur)
        } else {
            Some(now.max(max_other.saturating_add(1)))
        }
    }

    /// 忙时收下用户输入（插话、排队或答复）后立即顶到最前，不等本轮结束。
    /// 收下之后才取锁，等待驱动期间不占用全局排序锁。
    pub(in crate::sessions) async fn bump_after_user_input(
        &self,
        live: &crate::sessions::live::LiveSession,
    ) {
        let bump = self.begin_user_bump(live).await;
        let now = bump.now;
        if let Err(err) = live
            .commit_session_update(
                &self.engine,
                |state| {
                    let mut next = state.session.clone();
                    next.last_user_message_at = next.last_user_message_at.max(now);
                    if let Some(pin) = bump.pinned_at
                        && next.pinned_at.is_some()
                    {
                        next.pinned_at = Some(pin);
                    }
                    next.updated_at = next.updated_at.max(now);
                    Ok(next)
                },
                |state, next| {
                    state.session.last_user_message_at = next.last_user_message_at;
                    state.session.pinned_at = next.pinned_at;
                    state.session.updated_at = next.updated_at;
                },
            )
            .await
        {
            tracing::warn!(session_id = %live.id, "忙态更新用户发消息排序时间失败: {err}");
        }
    }

    pub(in crate::sessions) async fn live_for(
        &self,
        session_id: &str,
    ) -> Result<Arc<LiveSession>, SessionError> {
        validate_session_id(session_id)?;
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live);
        }
        // 不跨 SQLite I/O 持有全局 lives 锁，避免单次慢查询阻塞所有会话；
        // 先完成未归档会话的持久化 `deferred` 提问预构建再入表，防止并发读看到空提问快照。
        let stored = self.stored_session(session_id).await?;
        let deferred = if stored.archived {
            Vec::new()
        } else {
            self.engine
                .store
                .deferred_questions(Some(session_id), true)
                .await
                .map_err(engine::map_store)?
        };
        let candidate = Arc::new(LiveSession::new(stored));
        {
            let messages = self
                .engine
                .store
                .pending_messages(session_id)
                .await
                .map_err(engine::map_store)?;
            let mut state = candidate.inner.lock().await;
            for (msg, qid) in messages {
                if let Some(qid) = qid {
                    state.in_flight_deferred_answers.insert(qid, msg.id.clone());
                }
                state.queue.push_back(msg);
            }
            state.hold_if_nonempty();
            state.pending_questions = deferred;
            crate::sessions::pump::sync_pending_summary(&mut state);
        }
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
                let archived = latest.archived;
                let mut state = candidate.inner.lock().await;
                state.refresh_from_stored(latest);
                if archived {
                    state.pending_questions.clear();
                    state.queue.clear();
                    state.in_flight_deferred_answers.clear();
                }
                crate::sessions::pump::sync_pending_summary(&mut state);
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
        validate_session_id(session_id)?;
        self.engine
            .store
            .get_session(session_id)
            .await
            .map_err(engine::map_store)?
            .ok_or_else(|| bounded_not_found(session_id))
    }

    async fn try_mutate<F, G>(
        &self,
        session_id: &str,
        touch_updated_at: bool,
        update: F,
        apply_mem: G,
    ) -> Result<Session, SessionError>
    where
        F: FnOnce(&mut Session) -> Result<(), SessionError>,
        G: FnOnce(&mut Session, &Session),
    {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let _pin_guard = if !touch_updated_at {
            Some(self.reorder_pin_lock.lock().await)
        } else {
            None
        };
        let session = live
            .commit_session_update(
                &self.engine,
                |state| {
                    let mut candidate = state.session.clone();
                    update(&mut candidate)?;
                    if touch_updated_at {
                        candidate.updated_at = now_ms();
                    }
                    Ok(candidate)
                },
                |state, saved| apply_mem(&mut state.session, saved),
            )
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
        let live = self.live_for(session_id).await?;
        // 厂商模型探测可能启动外部 CLI，必须在获取 `live.action` 锁前执行；
        // 先核查归档态，避免已归档会话对空模型或非法参数误报 InvalidInput。
        let probed_provider = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            state.session.provider
        };
        let model = model.trim();
        if model.is_empty() {
            return Err(SessionError::InvalidInput("模型不能为空".into()));
        }
        validate_optional_cli_token("模型", Some(model))?;
        validate_optional_cli_token("推理强度", effort.as_deref())?;
        validate_optional_cli_token("上下文档位", context_tier.as_deref())?;
        let probed = self.engine.providers.probe_one(probed_provider).await;
        let _action = live.action.lock().await;
        let current = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.session.provider != probed_provider {
                return Err(SessionError::InvalidInput(
                    "会话已切换 Agent，请重新选择模型".into(),
                ));
            }
            state.session.clone()
        };
        // 子会话切模型同样受全局派工授权白名单约束，禁止绕过派工策略。
        if current.parent_id.is_some() && !self.is_model_delegated(current.provider, model).await? {
            return Err(SessionError::InvalidInput(format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                current.provider.as_str(),
                model
            )));
        }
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
        // 选了同一套参数不算切换，不打断自动继续。
        let changed = model_changed
            || next_effort != current.effort
            || next_fast != current.fast
            || next_thinking != current.thinking
            || next_tier != current.context_tier;
        let ended = changed && crate::sessions::resume::end_wait(&self.engine, &live).await?;
        let result = self
            .apply_model_locked(
                &live,
                ResolvedModel {
                    model: model.to_owned(),
                    effort: next_effort,
                    fast: next_fast,
                    thinking: next_thinking,
                    context_tier: next_tier,
                },
            )
            .await;
        self.settle_ended_wait(&live, ended).await?;
        result
    }

    pub async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<Session, SessionError> {
        let title = validate_session_title(title)?;
        if title.is_empty() {
            return Err(SessionError::InvalidInput("标题不能为空".into()));
        }
        self.try_mutate(
            session_id,
            true,
            move |session| {
                if session.archived {
                    return Err(SessionError::Archived);
                }
                session.title = title;
                Ok(())
            },
            |session, saved| {
                session.title.clone_from(&saved.title);
                session.updated_at = saved.updated_at;
            },
        )
        .await
    }

    pub async fn pin_session(
        &self,
        session_id: &str,
        pinned: bool,
    ) -> Result<Session, SessionError> {
        self.try_mutate(
            session_id,
            false,
            move |session| {
                if session.parent_id.is_some() {
                    return Err(SessionError::InvalidInput("子会话不支持置顶".into()));
                }
                if session.archived {
                    return Err(SessionError::Archived);
                }
                session.pinned_at = pinned.then(|| session.pinned_at.unwrap_or_else(now_ms));
                Ok(())
            },
            |session, saved| {
                session.pinned_at = saved.pinned_at;
            },
        )
        .await
    }

    /// 将会话标记为已读（幂等，且不改 `updated_at`），跨端同步消除未读状态；无需占 `live.action` 避免与流式/启动争锁。
    pub async fn mark_session_read(
        &self,
        session_id: &str,
        updated_at: i64,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let saved = live
            .commit_session_built_event(
                &self.engine,
                |state| {
                    if !state.session.unread || updated_at < state.unread_at {
                        return Ok(None);
                    }
                    let mut session = state.session.clone();
                    session.unread = false;
                    Ok(Some((session, None, ())))
                },
                |state, _, ()| state.session.unread = false,
            )
            .await?;
        let session = match saved {
            Some(session) => session,
            None => live.inner.lock().await.session.clone(),
        };
        Ok(self.engine.enrich(session).await)
    }

    pub async fn compact_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        // 能力探测可能拉起外部 CLI，在获取 `live.action` 前完成，避免阻塞会话交互与流式刷盘。
        let mut probed_provider = live.inner.lock().await.session.provider;
        let mut probed_info = self.engine.providers.probe_one(probed_provider).await;
        // 不持 `live.action` 执行探测与驱动冷启预热，避免 `warm_up()` 产出的 `SessionReset` 被延后穿插进压缩回合。
        let _action = loop {
            {
                let _action = live.action.lock().await;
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
                if current_provider != probed_provider {
                    drop(_action);
                    probed_provider = current_provider;
                    probed_info = self.engine.providers.probe_one(probed_provider).await;
                    continue;
                }
                if !probed_info.as_ref().is_some_and(|info| info.native_compact) {
                    return Err(SessionError::InvalidInput(format!(
                        "{} 不支持原生上下文压缩",
                        probed_provider.as_str()
                    )));
                }
            }
            live.ensure_driver_warm(&self.engine).await?;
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
        begin_compact(&self.engine, &live).await
    }

    /// 卸掉指定厂商当前处于空闲态的常驻驱动，使新修改的厂商级策略在下轮自动热重载生效。
    pub async fn reap_idle_provider(&self, provider: ProviderKind) -> usize {
        let lives: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut tasks = tokio::task::JoinSet::new();
        for live in lives {
            let engine = self.engine.clone();
            tasks.spawn(async move {
                let matched = {
                    let st = live.inner.lock().await;
                    st.session.provider == provider && st.driver.is_some()
                };
                matched && live.try_detach_if_idle(&engine).await
            });
        }
        let mut count = 0;
        while let Some(res) = tasks.join_next().await {
            if matches!(res, Ok(true)) {
                count += 1;
            }
        }
        count
    }
}
