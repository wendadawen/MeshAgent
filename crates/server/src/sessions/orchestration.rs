//! 会话编排支撑原语：子会话创建、系统唤醒、归属方审批/提问裁决、请求升级与热进程 MCP 刷新。

use std::collections::{BTreeMap, HashSet};

use mesh_protocol::{
    ApprovalDecision, CollabTurnStatus, DecisionActor, Event, PermissionMode, ProviderKind,
    Session, SessionStatus, TurnKind,
};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, ExtraMcpProvider, ToolAutoApproveChecker, now_ms};
use crate::sessions::live::{is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{TurnSpec, launch_turn};

const MAX_SYSTEM_QUEUE: usize = 32;
/// 每个父会话允许累积的“从未完成任何协作轮次”的空置子会话上限，防止无节制空建；历史已完成子会话不计入。
const MAX_UNSTARTED_CHILDREN: usize = 64;

/// 创建受父会话托管的单层子会话参数。
#[derive(Debug, Clone)]
pub struct CreateChildParams {
    pub id: String,
    pub parent_id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
    pub cwd: Option<String>,
    pub permission: PermissionMode,
}

impl SessionManager {
    /// 每个父会话允许同时处于运行中/等待审批（非终态）的并发子会话上限，防止并行失控耗尽资源。
    pub(crate) const MAX_RUNNING_CHILDREN: usize = 16;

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

    /// 获取单个会话的最新快照（优先取内存活跃态）。
    pub async fn get_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let session = if let Some(live) = self.lives.lock().await.get(session_id).cloned() {
            live.inner.lock().await.session.clone()
        } else {
            self.stored_session(session_id).await?
        };
        Ok(self.engine.enrich(session).await)
    }

    /// 读取持久化存储中的会话快照（供归档/恢复收尾核实已落盘状态）。
    pub async fn get_stored_session(
        &self,
        session_id: &str,
    ) -> Result<Option<Session>, SessionError> {
        self.engine
            .store
            .get_session(session_id)
            .await
            .map_err(engine::map_store)
    }

    /// 列出指定父会话的直属子会话快照（只读透传至会话存储）。
    pub async fn list_child_sessions(
        &self,
        parent_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Session>, SessionError> {
        self.engine
            .store
            .list_child_sessions(parent_id, include_archived)
            .await
            .map_err(engine::map_store)
    }

    /// 列出父会话当前处于运行中或等待审批（非终态）的未归档子会话 ID（优先取内存实时状态）。
    pub(crate) async fn running_child_ids(
        &self,
        parent_id: &str,
    ) -> Result<Vec<String>, SessionError> {
        let children = self
            .engine
            .store
            .list_child_sessions(parent_id, false)
            .await
            .map_err(engine::map_store)?;
        Ok(self.collect_running_child_ids(&children).await)
    }

    async fn collect_running_child_ids(&self, children: &[Session]) -> Vec<String> {
        let live_refs: Vec<_> = {
            let lives = self.lives.lock().await;
            children.iter().map(|c| lives.get(&c.id).cloned()).collect()
        };
        let mut running = Vec::new();
        for (child, live) in children.iter().zip(live_refs) {
            let status = match live {
                Some(live) => live.inner.lock().await.session.status,
                None => child.status,
            };
            if is_busy(status) {
                running.push(child.id.clone());
            }
        }
        running
    }

    /// 创建单层子会话（强制校验父会话存在、未归档、本身非子会话，且未超过并发运行子会话上限）。
    /// 历史已完成协作轮次的空闲子会话不占运行名额；校验与落库全程持父会话 `action` 锁，与归档互斥。
    pub async fn create_child_session(
        &self,
        params: CreateChildParams,
    ) -> Result<Session, SessionError> {
        // 先做无锁快速校验，避免无效父会话 ID 污染 `lives`。
        self.ensure_active_top_parent(&params.parent_id).await?;
        let parent_live = self.live_for(&params.parent_id).await?;
        let _parent_action = parent_live.action.lock().await;
        self.ensure_active_top_parent(&params.parent_id).await?;
        let children = self
            .engine
            .store
            .list_child_sessions(&params.parent_id, false)
            .await
            .map_err(engine::map_store)?;
        let running_count = self.collect_running_child_ids(&children).await.len();
        if running_count >= Self::MAX_RUNNING_CHILDREN {
            return Err(SessionError::InvalidInput(format!(
                "父会话同时运行的子会话已达上限 {}，请等待部分子会话完成后再创建",
                Self::MAX_RUNNING_CHILDREN
            )));
        }
        if children.len() >= MAX_UNSTARTED_CHILDREN {
            let completed_children: HashSet<String> = self
                .engine
                .store
                .list_collab_turns(&params.parent_id, None, false)
                .await
                .map_err(engine::map_store)?
                .into_iter()
                .filter(|t| t.status != CollabTurnStatus::Running)
                .map(|t| t.child_id)
                .collect();
            let unstarted_count = children
                .iter()
                .filter(|c| !completed_children.contains(&c.id))
                .count();
            if unstarted_count >= MAX_UNSTARTED_CHILDREN {
                return Err(SessionError::InvalidInput(format!(
                    "父会话未完成的空置子会话已达上限 {MAX_UNSTARTED_CHILDREN}，请先完成或归档已有子会话"
                )));
            }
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
            agent_models: BTreeMap::new(),
            cwd: params.cwd,
            permission: params.permission,
            status: SessionStatus::Idle,
            external_id: None,
            parent_id: Some(params.parent_id),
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
                if state.gate == QueueGate::Held
                    || (state.gate == QueueGate::Open
                        && state.current_turn.as_ref().is_some_and(|t| t.interrupting))
                {
                    // 搁置态或空队列打断收尾窗口都不会在回合结束后自动出队；显式拒收以便投递方保留待送状态并在空闲后重试。
                    return Err(SessionError::Busy);
                }
                if state.system_queue.len() >= MAX_SYSTEM_QUEUE
                    && let Some(dropped) = state.system_queue.pop_front()
                {
                    tracing::warn!(
                        session_id,
                        max_len = MAX_SYSTEM_QUEUE,
                        dropped_chars = dropped.chars().count(),
                        "系统唤醒队列已达上限，已淘汰最旧一条待处理唤醒"
                    );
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
        launch_turn(&self.engine, &live, TurnSpec::system(trimmed)).await?;
        Ok(false)
    }

    /// 由用户直接响应待处理审批请求（工具审批仅允许人裁决）；拒绝时若附带简短说明，原子转为纠偏指令。
    pub async fn respond_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
        reason: Option<String>,
    ) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let driver = {
            let state = live.inner.lock().await;
            if !state.pending.iter().any(|item| item.id == approval_id) {
                return Err(SessionError::NotFound(format!("审批不存在: {approval_id}")));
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
        let (rev, session) = {
            let mut state = live.inner.lock().await;
            state.pending.retain(|item| item.id != approval_id);
            state.flush_wait_if_clear();
            if state.pending.is_empty() && !state.has_blocking_questions() {
                state.session.status = SessionStatus::Running;
            }
            crate::sessions::pump_decisions::sync_pending_summary(&mut state);
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        live.persist_snapshot(
            &self.engine,
            rev,
            &session,
            Some(Event::ApprovalResolved {
                approval_id: approval_id.to_owned(),
                decision,
            }),
        )
        .await?;
        if decision == ApprovalDecision::Deny
            && let Some(note) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            let steered = crate::sessions::turn::try_steer(&self.engine, &live, note, &[]).await?;
            if !steered {
                let _ = crate::sessions::turn::enqueue(
                    &self.engine,
                    &live,
                    note.to_owned(),
                    Vec::new(),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// 由用户直接回答待处理提问请求。
    pub async fn respond_question(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
    ) -> Result<(), SessionError> {
        self.respond_question_inner(session_id, question_id, answer, None)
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
        self.respond_question_inner(child_id, question_id, answer, Some(parent_id))
            .await
    }

    async fn respond_question_inner(
        &self,
        session_id: &str,
        question_id: &str,
        answer: &str,
        expected_parent: Option<&str>,
    ) -> Result<(), SessionError> {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(SessionError::InvalidInput("回答不能为空".into()));
        }
        let actor = if expected_parent.is_some() {
            DecisionActor::ParentSession
        } else {
            DecisionActor::Human
        };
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
            } else if state.session.archived {
                return Err(SessionError::Archived);
            }
            let Some(item) = state
                .pending_questions
                .iter()
                .find(|item| item.id == question_id)
            else {
                return Err(SessionError::NotFound(format!("提问不存在: {question_id}")));
            };
            if expected_parent.is_some() && !item.awaiting_parent {
                return Err(SessionError::InvalidInput(
                    "该提问已升级给人处理，父会话无权再裁决".into(),
                ));
            }
            if item.deferred && expected_parent.is_some() && is_busy(state.session.status) {
                return Err(SessionError::Busy);
            }
            (state.driver.clone(), item.deferred)
        };
        if let Some(parent_id) = expected_parent {
            self.ensure_active_top_parent(parent_id).await?;
        }
        // 父代答异步提问（Codex / ACP）需以新协作轮次续跑；先校验派工权限/授权/并发上限并确保驱动就绪，失败时不提前丢弃待回答提问。
        let deferred_dispatch = if is_deferred && let Some(parent_id) = expected_parent {
            let child_snapshot = live.inner.lock().await.session.clone();
            self.ensure_collab_dispatch_allowed(parent_id, &child_snapshot, true)
                .await?;
            let dispatch = self
                .next_collab_dispatch(parent_id, session_id, Uuid::new_v4())
                .await?;
            live.ensure_driver(&self.engine).await?;
            Some(dispatch)
        } else {
            None
        };
        if is_deferred {
            if let Some(dispatch) = deferred_dispatch {
                let spec = TurnSpec::collab(TurnKind::Chat, answer, dispatch);
                crate::sessions::turn::launch_turn_as(
                    &self.engine,
                    &live,
                    spec,
                    crate::sessions::turn::LaunchMode::Warm,
                )
                .await?;
            } else {
                // 保持 `_action` 先启动/入队回复，仅在确认成功后才移除待回答提问并广播 QuestionResolved。
                if is_busy(live.inner.lock().await.session.status) {
                    crate::sessions::turn::enqueue(
                        &self.engine,
                        &live,
                        answer.to_owned(),
                        Vec::new(),
                    )
                    .await?;
                } else {
                    let spec = TurnSpec::chat(answer, Vec::new(), false);
                    launch_turn(&self.engine, &live, spec).await?;
                }
            }
        } else {
            let Some(driver) = driver else {
                return Err(SessionError::Provider("会话驱动未就绪".into()));
            };
            driver
                .respond_question(question_id, answer)
                .await
                .map_err(provider_err)?;
        }
        let (rev, session) = {
            let mut state = live.inner.lock().await;
            state
                .pending_questions
                .retain(|item| item.id != question_id);
            if !is_deferred {
                state.flush_wait_if_clear();
                if state.pending.is_empty() && !state.has_blocking_questions() {
                    state.session.status = SessionStatus::Running;
                }
            }
            crate::sessions::pump_decisions::sync_pending_summary(&mut state);
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        live.persist_snapshot(
            &self.engine,
            rev,
            &session,
            Some(Event::QuestionResolved {
                question_id: question_id.to_owned(),
                answer: answer.to_owned(),
                resolved_by: actor,
            }),
        )
        .await?;
        Ok(())
    }

    /// 将子会话待父会话裁决的提问升级上报给人（幂等：已处理或已上报返回 `Ok(false)`）。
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
        let updated_snapshot = {
            let mut state = live.inner.lock().await;
            let mut hit = false;
            for item in &mut state.pending_questions {
                if item.id == request_id && item.awaiting_parent {
                    item.awaiting_parent = false;
                    hit = true;
                }
            }
            if hit {
                crate::sessions::pump_decisions::sync_pending_summary(&mut state);
                Some(state.snapshot())
            } else {
                None
            }
        };
        if let Some((rev, session)) = updated_snapshot {
            live.persist_snapshot(
                &self.engine,
                rev,
                &session,
                Some(Event::RequestEscalated {
                    request_id: request_id.to_owned(),
                }),
            )
            .await?;
            return Ok(true);
        }
        Ok(false)
    }
}
