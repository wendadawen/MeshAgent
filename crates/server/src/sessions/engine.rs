//! 会话引擎共享依赖：存储、厂商注册表、数据目录与事件广播。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mesh_protocol::{Event, EventEnvelope, ExternalMcpServer, ProviderKind, Session};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::sessions::SessionError;
use crate::sessions::live::LiveSession;
use crate::storage::{SqliteStore, StoreError};

/// 会话级动态额外 MCP 提供器（由装配层注入，直接接收已解析的工作目录与内置浏览器开关，避免重复推导路径或反向依赖上层）。
pub type ExtraMcpProvider =
    Arc<dyn Fn(&Session, &Path, bool) -> Vec<ExternalMcpServer> + Send + Sync>;

/// 内置免审工具校验器（由装配层注入，严格限定顶层主会话与精确工具名白名单，避免 `sessions` 硬编码 `team` 标识）。
pub type ToolAutoApproveChecker = Arc<dyn Fn(&Session, &str) -> bool + Send + Sync>;

/// 全局派工授权清单（厂商 -> 允许模型 ID 列表）。
pub(super) type DelegatedModelsMap = BTreeMap<ProviderKind, Vec<String>>;

/// 会话引擎在各子模块之间传递的只读依赖。
#[derive(Clone)]
pub(super) struct Engine {
    pub store: Arc<SqliteStore>,
    pub providers: Arc<ProviderRegistry>,
    pub events: broadcast::Sender<EventEnvelope>,
    /// 串行化「SQLite 分配序号 + 广播入队」，避免并发会话推流出现乱序序号被客户端误丢。
    pub publish_lock: Arc<Mutex<()>>,
    /// 服务进入停机阶段时置位，阻断在途请求继续拉起新子进程。
    pub shutting_down: Arc<AtomicBool>,
    /// 各厂商自动压缩策略（由网关设置层注入，避免会话层硬编码存储键）。
    pub auto_compact: Arc<RwLock<BTreeMap<ProviderKind, String>>>,
    /// 全局派工授权清单缓存（由网关设置层经 `set_delegated_models` 注入；未注入时回退读取存储）。
    pub delegated_models: Arc<RwLock<Option<DelegatedModelsMap>>>,
    /// 是否默认挂载内置隔离浏览器 MCP（由网关设置层同步）。
    pub browser_mcp_enabled: Arc<AtomicBool>,
    /// 可选的会话级额外 MCP 提供器（如父会话内置总控、后台任务与隔离浏览器 MCP）。
    pub extra_mcps: Arc<RwLock<Option<ExtraMcpProvider>>>,
    /// 可选的内置工具免审校验器（由 `team` 在装配层注入）。
    pub auto_approve_tool: Arc<RwLock<Option<ToolAutoApproveChecker>>>,
    pub data_dir: PathBuf,
}

impl Engine {
    /// 为无项目会话分配并确保独立沙箱目录 `~/.meshagent/v4/sessions/<id>/workspace/` 存在；
    /// 若为无项目父会话拉起的子会话（`cwd = None` 且 `parent_id = Some(pid)`），共用父会话沙箱目录。
    pub(super) async fn resolve_working_dir(
        &self,
        session: &Session,
    ) -> Result<PathBuf, SessionError> {
        if let Some(cwd) = session.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
            return Ok(PathBuf::from(cwd));
        }
        let owner_id = session.parent_id.as_deref().unwrap_or(&session.id);
        let sandbox = self
            .data_dir
            .join("sessions")
            .join(owner_id)
            .join("workspace");
        tokio::fs::create_dir_all(&sandbox)
            .await
            .map_err(|err| SessionError::Storage(format!("创建无项目沙箱目录失败: {err}")))?;
        Ok(sandbox)
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub(super) fn browser_mcp_enabled(&self) -> bool {
        self.browser_mcp_enabled.load(Ordering::Relaxed)
    }

    pub(super) async fn resolved_auto_compact_for(
        &self,
        provider: ProviderKind,
        context_limit: u64,
    ) -> Option<String> {
        let raw = self.auto_compact.read().await.get(&provider).cloned();
        mesh_providers::auto_compact::resolve_launch_auto_compact(
            provider,
            raw.as_deref(),
            context_limit,
        )
    }

    pub(super) async fn resolved_auto_compact(&self, session: &Session) -> Option<String> {
        self.resolved_auto_compact_for(session.provider, session.context_limit)
            .await
    }

    pub(super) async fn enrich_session(&self, session: &mut Session) {
        let policies = self.auto_compact.read().await;
        crate::sessions::telemetry::apply_auto_compact_threshold(session, &policies);
    }

    pub(super) async fn enrich(&self, mut session: Session) -> Session {
        self.enrich_session(&mut session).await;
        session
    }

    pub(super) async fn enrich_sessions(&self, sessions: &mut [Session]) {
        let policies = self.auto_compact.read().await;
        for session in sessions {
            crate::sessions::telemetry::apply_auto_compact_threshold(session, &policies);
        }
    }
}

pub(super) use crate::util::now_ms;

pub(super) fn map_store(err: StoreError) -> SessionError {
    SessionError::Storage(err.to_string())
}

async fn persist(engine: &Engine, session: &Session) -> Result<(), SessionError> {
    engine.store.save_session(session).await.map_err(map_store)
}

/// 新建会话还没有内存实例；后续变更统一由 LiveSession 的版本闸门提交。
pub(super) async fn persist_and_publish(
    engine: &Engine,
    session: &Session,
) -> Result<(), SessionError> {
    persist(engine, session).await?;
    publish_session(engine, session).await
}

impl LiveSession {
    /// 单事务提交归档/恢复（含 `SessionUpdated` 与可选的 `TurnFinished`/`QueueUpdated`），
    /// 仅在数据库落盘成功后精准更新内存字段与清理队列/待决审批，绝不覆写并发状态或提前丢态。
    pub(super) async fn commit_archive(
        &self,
        engine: &Engine,
        next: &Session,
        mut extra_events: Vec<Event>,
        archiving: bool,
    ) -> Result<Session, SessionError> {
        let mut last = self.persist_gate.lock().await;
        let mut enriched = next.clone();
        engine.enrich_session(&mut enriched).await;
        let mut events = Vec::with_capacity(1 + extra_events.len());
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        events.append(&mut extra_events);
        let _guard = engine.publish_lock.lock().await;
        let saved = engine
            .store
            .save_session_events(next, events)
            .await
            .map_err(map_store)?;
        let committed = {
            let mut state = self.inner.lock().await;
            if archiving {
                let _ = state.finish_turn_state(false, true);
                state.queue.clear();
                state.system_queue.clear();
                state.pending.clear();
                state.pending_questions.clear();
                state.gate = crate::sessions::queue_state::QueueGate::Open;
                state.session.archived = true;
                state.session.pinned_at = None;
                state.session.status = mesh_protocol::SessionStatus::Idle;
                state.session.process_alive = false;
                state.session.pending_summary = None;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
            } else {
                state.session.archived = false;
                state.session.status = mesh_protocol::SessionStatus::Idle;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
            }
            *last = state.advance_rev();
            state.session.clone()
        };
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(committed)
    }

    /// 会话内有序提交。历史快照可以丢弃，独立的审批、上下文等业务事件仍须发布。
    pub(super) async fn persist_snapshot(
        &self,
        engine: &Engine,
        rev: u64,
        session: &Session,
        event: Option<Event>,
    ) -> Result<(), SessionError> {
        let mut last = self.persist_gate.lock().await;
        if rev < *last {
            if let Some(event) = event {
                publish(engine, Some(&session.id), event).await?;
            }
            return Ok(());
        }
        let mut enriched = session.clone();
        engine.enrich_session(&mut enriched).await;
        let _guard = engine.publish_lock.lock().await;
        let mut events = Vec::with_capacity(2);
        events.extend(event);
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        let saved = engine
            .store
            .save_session_events(session, events)
            .await
            .map_err(map_store)?;
        *last = rev;
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(())
    }
}

/// 落盘一条事件并按严格单调序号顺序广播给已连接的客户端。
pub(super) async fn publish(
    engine: &Engine,
    session_id: Option<&str>,
    event: Event,
) -> Result<EventEnvelope, SessionError> {
    let _guard = engine.publish_lock.lock().await;
    let envelope = engine
        .store
        .append_event(session_id, event)
        .await
        .map_err(map_store)?;
    let _ = engine.events.send(envelope.clone());
    Ok(envelope)
}

/// 广播最新的会话元数据快照事件。
async fn publish_session(engine: &Engine, session: &Session) -> Result<(), SessionError> {
    let mut enriched = session.clone();
    engine.enrich_session(&mut enriched).await;
    publish(
        engine,
        Some(&session.id),
        Event::SessionUpdated {
            session: Box::new(enriched),
        },
    )
    .await?;
    Ok(())
}

/// 拼装可读的模型参数标签（如 `gpt-5 · 256k · medium · fast`），记录于回合页脚。
pub(super) fn format_model_label(session: &Session) -> String {
    let mut label = session.model.clone();
    if let Some(tier) = session.context_tier.as_deref().filter(|s| !s.is_empty()) {
        label.push_str(" · ");
        label.push_str(tier);
    }
    if let Some(eff) = session.effort.as_deref().filter(|s| !s.is_empty()) {
        label.push_str(" · ");
        label.push_str(eff);
    }
    if session.thinking {
        label.push_str(" · thinking");
    }
    if session.fast {
        label.push_str(" · fast");
    }
    label
}
