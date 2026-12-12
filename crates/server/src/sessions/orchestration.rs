//! 会话编排支撑原语：编组配置、子会话创建、系统唤醒、归属方审批/提问裁决、请求升级与热进程 MCP 刷新。

use std::collections::HashSet;

use mesh_protocol::{
    ApprovalDecision, DecisionActor, Event, PermissionMode, ProviderKind, RosterRow, Session,
    SessionRoster, SessionStatus,
};
use mesh_providers::ProviderRegistry;
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, ExtraMcpProvider, ToolAutoApproveChecker, now_ms};
use crate::sessions::live::{is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::sessions::records::resolve_provider_model;
use crate::sessions::turn::{begin_system_turn, begin_turn};

const MIN_ROW_COUNT: u8 = 1;
const MAX_ROW_COUNT: u8 = 8;
const MAX_ROSTER_ROWS: usize = 16;
const MAX_SYSTEM_QUEUE: usize = 32;

/// 创建受父会话托管的单层子会话参数。
#[derive(Debug, Clone)]
pub struct CreateChildParams {
    pub id: String,
    pub parent_id: String,
    pub roster_row_id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
    pub cwd: Option<String>,
    pub worktree_branch: Option<String>,
    pub worktree_base_branch: Option<String>,
    pub permission: PermissionMode,
}

/// 校验并规范化编组配置（并发人数 1–8、去重行 ID、按厂商能力归一化模型参数）。
pub(super) async fn validate_and_normalize_roster(
    providers: &ProviderRegistry,
    roster: SessionRoster,
) -> Result<SessionRoster, SessionError> {
    if roster.rows.len() > MAX_ROSTER_ROWS {
        return Err(SessionError::InvalidInput(format!(
            "子会话编组最多支持 {MAX_ROSTER_ROWS} 行"
        )));
    }
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(roster.rows.len());
    for row in roster.rows {
        if row.count < MIN_ROW_COUNT || row.count > MAX_ROW_COUNT {
            return Err(SessionError::InvalidInput(format!(
                "编组并发人数必须在 {MIN_ROW_COUNT}–{MAX_ROW_COUNT} 之间"
            )));
        }
        let id = {
            let trimmed = row.id.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
                let generated = format!("row-{}", &Uuid::new_v4().to_string()[..8]);
                seen.insert(generated.clone());
                generated
            } else {
                trimmed.to_owned()
            }
        };
        let (model, effort, fast, thinking, context_tier) = resolve_provider_model(
            providers,
            row.provider,
            (!row.model.trim().is_empty()).then_some(row.model),
            row.effort,
            row.fast,
            row.thinking,
            row.context_tier,
        )
        .await?;
        normalized.push(RosterRow {
            id,
            provider: row.provider,
            model,
            effort,
            fast,
            thinking,
            context_tier,
            permission: row.permission,
            count: row.count,
        });
    }
    Ok(SessionRoster {
        rows: normalized,
        silent_wake_minutes: roster.silent_wake_minutes.min(180),
    })
}

impl SessionManager {
    /// 注入会话级动态额外 MCP 提供器（由 `lib.rs` 装配，严禁 `sessions` 反向依赖 `team`）。
    pub async fn set_extra_mcp_provider(&self, provider: ExtraMcpProvider) {
        *self.engine.extra_mcps.write().await = Some(provider);
    }

    /// 注入内置工具免审校验器（由 `lib.rs` 装配，严禁 `sessions` 硬编码 `team` 标识）。
    pub async fn set_auto_approve_tool(&self, checker: ToolAutoApproveChecker) {
        *self.engine.auto_approve_tool.write().await = Some(checker);
    }

    /// 标记全部已加载会话的 MCP 配置已变更，并立即卸载空闲热进程使新配置生效。
    pub async fn mark_all_mcp_dirty(&self) {
        let lives: Vec<_> = self.lives.lock().await.values().cloned().collect();
        for live in lives {
            live.inner.lock().await.mcp_dirty = true;
            let _ = live.detach_if_idle(&self.engine, None).await;
        }
    }

    /// 强制停止指定会话的热常驻驱动进程（例如清理 worktree 目录前先释放句柄）。
    pub async fn force_stop_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        live.force_stop_and_emit(&self.engine).await;
        Ok(())
    }

    /// 获取单个会话的最新快照（优先取内存活跃态）。
    pub async fn get_session(&self, session_id: &str) -> Result<Session, SessionError> {
        if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            return Ok(live.inner.lock().await.session.clone());
        }
        self.load_session(session_id).await
    }

    /// 更新顶层会话的子会话编组；仅在「空 ↔ 非空」切换时标记并尽量平滑重建热进程以挂载/卸载总控 MCP。
    pub async fn set_session_roster(
        &self,
        session_id: &str,
        roster: SessionRoster,
    ) -> Result<Session, SessionError> {
        let normalized = validate_and_normalize_roster(&self.engine.providers, roster).await?;
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let (updated, toggled_mcp, should_detach_idle) = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if state.session.parent_id.is_some() {
                return Err(SessionError::InvalidInput(
                    "子会话不能配置编组或拉起子会话".into(),
                ));
            }
            let was_empty = state.session.roster.is_empty();
            let now_empty = normalized.is_empty();
            let toggled = was_empty != now_empty;
            state.session.roster = normalized;
            state.session.updated_at = now_ms();
            if toggled {
                state.mcp_dirty = true;
            }
            let detach_idle = toggled && state.driver.is_some() && !is_busy(state.session.status);
            (state.session.clone(), toggled, detach_idle)
        };
        engine::persist(&self.engine, &updated).await?;
        engine::publish_session(&self.engine, &updated).await?;
        if toggled_mcp && should_detach_idle {
            let _ = live.detach_if_idle_locked(&self.engine, None).await;
        }
        Ok(updated)
    }

    /// 创建单层子会话（强制校验父会话存在、未归档且本身非子会话）。
    pub async fn create_child_session(
        &self,
        params: CreateChildParams,
    ) -> Result<Session, SessionError> {
        let parent = self.get_session(&params.parent_id).await?;
        if parent.archived {
            return Err(SessionError::Archived);
        }
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput(
                "仅顶层主会话允许创建单层子会话".into(),
            ));
        }
        let now = now_ms();
        let session = Session {
            id: params.id,
            title: params.title.trim().to_owned(),
            provider: params.provider,
            model: params.model,
            effort: params.effort,
            fast: params.fast,
            thinking: params.thinking,
            context_tier: params.context_tier,
            agent_profiles: None,
            handoff_after_seq: None,
            cwd: params.cwd,
            permission: params.permission,
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: Some(params.parent_id),
            worktree_branch: params.worktree_branch,
            worktree_base_branch: params.worktree_base_branch,
            roster_row_id: Some(params.roster_row_id),
            roster: SessionRoster::default(),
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

    /// 父派发与用户发送争用同一把锁。忙时不抢占，也不落入用户排队消息；并按准确 `turn_id` 持久化协作轮次。
    pub async fn dispatch_child_turn(
        &self,
        parent_id: &str,
        child_id: &str,
        turn_id: Uuid,
        text: &str,
    ) -> Result<(), SessionError> {
        self.dispatch_child_turn_inner(parent_id, child_id, turn_id, text, false)
            .await?;
        Ok(())
    }

    /// 合并或丢弃子会话 worktree 后清空会话上的分支字段，并避免 `cwd` 悬空指向已删除目录。
    pub async fn clear_worktree_branch(
        &self,
        session_id: &str,
        fallback_cwd: Option<String>,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(session_id).await?;
        let _action = live.action.lock().await;
        let updated = {
            let mut state = live.inner.lock().await;
            state.session.worktree_branch = None;
            state.session.worktree_base_branch = None;
            if fallback_cwd.is_some() {
                state.session.cwd = fallback_cwd;
            }
            state.session.updated_at = now_ms();
            state.session.clone()
        };
        engine::persist(&self.engine, &updated).await?;
        engine::publish_session(&self.engine, &updated).await?;
        Ok(updated)
    }

    /// 由 Hub 自动向父会话发送系统唤醒消息（忙碌时写入专用系统队列保持 `TurnKind::System`，空闲时立即执行）。
    pub async fn send_system_message(
        &self,
        session_id: &str,
        text: String,
    ) -> Result<bool, SessionError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let busy = {
            let mut state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) {
                if state.system_queue.len() >= MAX_SYSTEM_QUEUE {
                    state.system_queue.pop_front();
                }
                state.system_queue.push_back(trimmed.to_owned());
                true
            } else {
                false
            }
        };
        if busy {
            return Ok(true);
        }
        live.ensure_driver(&self.engine).await?;
        begin_system_turn(&self.engine, &live, trimmed).await?;
        Ok(false)
    }

    /// 按指定决策者（`Human` 或 `ParentSession`）响应待处理审批请求。
    pub async fn respond_approval_as(
        &self,
        session_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
        actor: DecisionActor,
    ) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            let Some(item) = state.pending.iter().find(|item| item.id == approval_id) else {
                return Err(SessionError::NotFound(format!("审批不存在: {approval_id}")));
            };
            if item.history == Some(true) {
                if actor != DecisionActor::Human || decision != ApprovalDecision::Deny {
                    return Err(SessionError::InvalidInput(
                        "跨会话查阅必须由用户明确选择来源".into(),
                    ));
                }
                drop(state);
                return super::history::resolve_locked(&self.engine, &live, approval_id, None)
                    .await;
            }
            if actor == DecisionActor::ParentSession && !item.awaiting_parent {
                return Err(SessionError::InvalidInput(
                    "该审批已升级给人处理，父会话无权再裁决".into(),
                ));
            }
            state.driver.clone()
        };
        let Some(driver) = driver else {
            return Err(SessionError::Provider("会话驱动未就绪".into()));
        };
        driver
            .respond_approval(approval_id, decision)
            .await
            .map_err(provider_err)?;
        let session = {
            let mut state = live.inner.lock().await;
            state.pending.retain(|item| item.id != approval_id);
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
            Event::ApprovalResolved {
                approval_id: approval_id.to_owned(),
                history_source_id: None,
                decision,
                resolved_by: actor,
            },
        )
        .await?;
        engine::publish_session(&self.engine, &session).await
    }

    /// 按指定决策者（`Human` 或 `ParentSession`）回答待处理提问请求。
    pub async fn respond_question_as(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
        actor: DecisionActor,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(session_id, question_id, answer, actor, None)
            .await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后代答子会话提问（不持双锁）。
    pub async fn respond_owned_child_question(
        &self,
        parent_id: &str,
        child_id: &str,
        question_id: &str,
        answer: &str,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(
            child_id,
            question_id,
            answer,
            DecisionActor::ParentSession,
            Some(parent_id),
        )
        .await
    }

    async fn respond_question_inner(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
        actor: DecisionActor,
        expected_parent: Option<&str>,
    ) -> Result<(), SessionError> {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(SessionError::InvalidInput("回答不能为空".into()));
        }
        let live = if let Some(parent_id) = expected_parent {
            let Some(live) = self
                .existing_owned_child_live(parent_id, session_id)
                .await?
            else {
                return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
            };
            live
        } else {
            self.live_for(session_id).await?
        };
        live.touch().await;
        let _action = live.action.lock().await;
        let (driver, is_deferred) = {
            let state = live.inner.lock().await;
            if let Some(parent_id) = expected_parent {
                Self::check_owned_child(&state.session, parent_id)?;
            } else {
                if actor == DecisionActor::ParentSession && state.session.parent_id.is_none() {
                    return Err(SessionError::InvalidInput(
                        "该会话不是附属子会话，父会话无权代答".into(),
                    ));
                }
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
            }
            let Some(item) = state
                .pending_questions
                .iter()
                .find(|item| item.id == question_id)
            else {
                return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
            };
            if actor == DecisionActor::ParentSession && !item.awaiting_parent {
                return Err(SessionError::InvalidInput(
                    "该提问已升级给人处理，父会话无权再裁决".into(),
                ));
            }
            if item.deferred
                && (expected_parent.is_some() || actor == DecisionActor::ParentSession)
                && is_busy(state.session.status)
            {
                return Err(SessionError::Busy);
            }
            (state.driver.clone(), item.deferred)
        };
        if let Some(parent_id) = expected_parent {
            self.ensure_active_top_parent(parent_id).await?;
        }
        if !is_deferred {
            let Some(driver) = driver else {
                return Err(SessionError::Provider("会话驱动未就绪".into()));
            };
            driver
                .respond_question(question_id, answer)
                .await
                .map_err(provider_err)?;
        }
        let session = {
            let mut state = live.inner.lock().await;
            state
                .pending_questions
                .retain(|item| item.id != question_id);
            if !is_deferred {
                state.flush_wait_if_clear();
                if state.pending.is_empty() && state.pending_questions.is_empty() {
                    state.session.status = SessionStatus::Running;
                }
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
                resolved_by: actor,
            },
        )
        .await?;
        engine::publish_session(&self.engine, &session).await?;
        if is_deferred {
            if expected_parent.is_some() || actor == DecisionActor::ParentSession {
                live.ensure_driver(&self.engine).await?;
                begin_turn(&self.engine, &live, answer, Vec::new()).await?;
            } else {
                drop(_action);
                self.send_message(session_id, answer, Vec::new(), false)
                    .await?;
            }
        }
        Ok(())
    }

    /// 将子会话待父会话裁决的审批或提问升级上报给人（幂等：已处理或已上报返回 `Ok(false)`）。
    pub async fn escalate_request(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool, SessionError> {
        self.escalate_request_inner(session_id, request_id, None)
            .await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后再上报待父裁决请求（不持双锁）。
    pub async fn escalate_owned_child_request(
        &self,
        parent_id: &str,
        child_id: &str,
        request_id: &str,
    ) -> Result<bool, SessionError> {
        self.escalate_request_inner(child_id, request_id, Some(parent_id))
            .await
    }

    async fn escalate_request_inner(
        &self,
        session_id: &str,
        request_id: &str,
        expected_parent: Option<&str>,
    ) -> Result<bool, SessionError> {
        let live = if let Some(parent_id) = expected_parent {
            let Some(live) = self
                .existing_owned_child_live(parent_id, session_id)
                .await?
            else {
                return Ok(false);
            };
            live
        } else {
            self.live_for(session_id).await?
        };
        let _action = live.action.lock().await;
        if let Some(parent_id) = expected_parent {
            Self::check_owned_child(&live.inner.lock().await.session, parent_id)?;
            self.ensure_active_top_parent(parent_id).await?;
        }
        let (changed, is_question) = {
            let mut state = live.inner.lock().await;
            let mut hit = false;
            let mut question = false;
            for item in &mut state.pending {
                if item.id == request_id && item.awaiting_parent {
                    item.awaiting_parent = false;
                    hit = true;
                }
            }
            for item in &mut state.pending_questions {
                if item.id == request_id && item.awaiting_parent {
                    item.awaiting_parent = false;
                    hit = true;
                    question = true;
                }
            }
            (hit, question)
        };
        if changed {
            engine::publish(
                &self.engine,
                Some(session_id),
                Event::RequestEscalated {
                    request_id: request_id.to_owned(),
                    is_question,
                },
            )
            .await?;
        }
        Ok(changed)
    }
}
