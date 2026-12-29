//! 会话编排支撑原语：子会话创建、系统唤醒、归属方审批/提问裁决、请求升级与热进程 MCP 刷新。

mod decisions;
mod escalate;

use std::collections::{BTreeMap, HashSet};

use mesh_protocol::{CollabTurnStatus, PermissionMode, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, ExtraMcpProvider, IdleExemptProvider, ToolAutoApproveChecker};
use crate::sessions::live::is_busy;
use crate::sessions::manager::SessionManager;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::turn::{TurnSpec, launch_turn};
use crate::util::now_ms;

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

    /// 注入空闲休眠豁免会话提供器（由 `lib.rs` 装配，避免等待后台命令或定时唤醒的会话被空闲休眠）。
    pub async fn set_idle_exempt_provider(&self, provider: IdleExemptProvider) {
        *self.engine.idle_exempt.write().await = Some(provider);
    }

    /// 两阶段刷新全部已加载会话的 MCP 配置：先全量标脏，再并发卸载空闲热进程；
    /// 对瞬时被非回合控制操作占用 `action` 锁的空闲会话作有界等待并补卸载，既无全局队头阻塞也不漏卸热进程。
    pub async fn mark_all_mcp_dirty(&self) {
        let lives: Vec<_> = self.lives.lock().await.values().cloned().collect();
        for live in &lives {
            live.inner.lock().await.mcp_dirty = true;
        }
        let mut tasks = tokio::task::JoinSet::new();
        for live in lives {
            let engine = self.engine.clone();
            tasks.spawn(async move {
                if live.try_detach_if_idle(&engine).await {
                    return;
                }
                let need_wait = {
                    let state = live.inner.lock().await;
                    state.driver.is_some() && state.mcp_dirty && state.can_detach_driver()
                };
                if need_wait
                    && let Ok(_action) =
                        tokio::time::timeout(std::time::Duration::from_secs(2), live.action.lock())
                            .await
                {
                    live.detach_if_idle_locked(&engine, None).await;
                }
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    /// 获取单个会话的最新快照（优先取内存活跃态，先释放全局 `lives` 锁再读会话 `inner` 锁）。
    pub async fn get_session(&self, session_id: &str) -> Result<Session, SessionError> {
        let live = self.lives.lock().await.get(session_id).cloned();
        let session = if let Some(live) = live {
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

    /// 列出指定父会话的直属子会话快照（叠加内存活跃态）。
    pub async fn list_child_sessions(
        &self,
        parent_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Session>, SessionError> {
        let mut children = self
            .engine
            .store
            .list_child_sessions(parent_id, include_archived)
            .await
            .map_err(engine::map_store)?;
        self.overlay_live_sessions(&mut children).await;
        if !include_archived {
            children.retain(|child| !child.archived);
        }
        Ok(children)
    }

    /// 列出父会话当前处于运行中或等待审批（非终态）的未归档子会话 ID（优先取内存实时状态）。
    pub(crate) async fn running_child_ids(
        &self,
        parent_id: &str,
    ) -> Result<Vec<String>, SessionError> {
        let children = self.list_child_sessions(parent_id, false).await?;
        Ok(children
            .into_iter()
            .filter(|child| is_busy(child.status))
            .map(|child| child.id)
            .collect())
    }

    /// 创建单层子会话（强制校验父会话存在、未归档、本身非子会话，且未超过并发运行子会话上限）。
    /// 历史已完成协作轮次的空闲子会话不占运行名额；校验与落库全程持父会话 `action` 锁，与归档互斥。
    pub async fn create_child_session(
        &self,
        params: CreateChildParams,
    ) -> Result<Session, SessionError> {
        let title = crate::sessions::records::validate_session_title(&params.title)?;
        // 先做无锁快速校验，避免无效父会话 ID 污染 `lives`。
        self.ensure_active_top_parent(&params.parent_id).await?;
        let parent_live = self.live_for(&params.parent_id).await?;
        let _parent_action = parent_live.action.lock().await;
        let parent = self.ensure_active_top_parent(&params.parent_id).await?;
        if parent.permission != PermissionMode::Auto && params.permission == PermissionMode::Auto {
            return Err(SessionError::InvalidInput(
                "Ask 模式父会话无权创建 Auto 模式子会话".into(),
            ));
        }
        let children = self.list_child_sessions(&params.parent_id, false).await?;
        let mut active_ids: HashSet<String> = children
            .iter()
            .filter(|child| is_busy(child.status))
            .map(|child| child.id.clone())
            .collect();
        if let Some(reserved) =
            crate::util::lock_unpoisoned(&self.dispatch_slots).get(&params.parent_id)
        {
            active_ids.extend(reserved.iter().cloned());
        }
        if active_ids.len() >= Self::MAX_RUNNING_CHILDREN {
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
            title,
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
            if state.gate == QueueGate::Held {
                // 搁置态下无论 Idle/Error/Running 都严禁绕过闸门抢跑，避免乱序饿死 system_queue 或击穿用户暂停队列。
                return Err(SessionError::Busy);
            }
            if is_busy(state.session.status) {
                if state.gate == QueueGate::Open
                    && state.current_turn.as_ref().is_some_and(|t| t.interrupting)
                {
                    // 空队列打断收尾窗口都不会在回合结束后自动出队；显式拒收以便投递方保留待送状态并在空闲后重试。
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
}
