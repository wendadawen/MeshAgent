//! 会话引擎共享依赖：存储、厂商注册表、数据目录与事件广播。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use mesh_protocol::{
    ClaudeCacheTtlConfig, Event, EventEnvelope, ExternalMcpServer, ProviderKind, Session,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::sessions::SessionError;
use crate::storage::{SqliteStore, StoreError};

/// 会话级动态额外 MCP 提供器（由装配层注入，直接接收已解析的工作目录与内置浏览器开关，避免重复推导路径或反向依赖上层）。
pub type ExtraMcpProvider =
    Arc<dyn Fn(&Session, &Path, bool) -> Vec<ExternalMcpServer> + Send + Sync>;

/// 内置免审工具校验器（由装配层注入，严格限定顶层主会话与精确工具名白名单，避免 `sessions` 硬编码 `team` 标识）。
pub type ToolAutoApproveChecker = Arc<dyn Fn(&Session, &str) -> bool + Send + Sync>;

/// 空闲休眠豁免会话提供器（由装配层注入，例如返回仍有活跃后台命令、定时器或待投递唤醒的会话编号集合）。
pub type IdleExemptProvider =
    Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, HashSet<String>> + Send + Sync>;

/// 全局派工授权清单（厂商 -> 允许模型 ID 列表）。
pub(super) type DelegatedModelsMap = BTreeMap<ProviderKind, Vec<String>>;
/// 派工可用性探测短期缓存（带单调 `epoch` 防止 `clear()` 后慢探测覆写脏结果，避免双锁内直调阻塞式 `probe_one`）。
#[derive(Default)]
pub(super) struct DelegationProbeCache {
    epoch: u64,
    entries: HashMap<ProviderKind, (Instant, bool, Vec<String>)>,
}

impl DelegationProbeCache {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.entries.clear();
    }

    pub(super) fn record(
        &mut self,
        expected_epoch: u64,
        provider: ProviderKind,
        available: bool,
        avail_ids: Vec<String>,
    ) {
        if self.epoch == expected_epoch {
            self.entries
                .insert(provider, (Instant::now(), available, avail_ids));
        }
    }

    pub(super) fn remove(&mut self, expected_epoch: u64, provider: ProviderKind) {
        if self.epoch == expected_epoch {
            self.entries.remove(&provider);
        }
    }

    pub(super) fn get(&self, provider: &ProviderKind) -> Option<&(Instant, bool, Vec<String>)> {
        self.entries.get(provider)
    }
}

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
    /// Claude Code 主会话与子代理的 Prompt Cache TTL 策略（默认主 1h / 子 5m）。
    pub claude_cache_ttl: Arc<RwLock<ClaudeCacheTtlConfig>>,
    /// 全局派工授权清单缓存（由网关设置层经 `set_delegated_models` 注入；未注入时回退读取存储）。
    pub delegated_models: Arc<RwLock<Option<DelegatedModelsMap>>>,
    /// 厂商探测结果短期缓存（供临界区内无阻塞复核派工可用性）。
    pub delegation_probe_cache: Arc<RwLock<DelegationProbeCache>>,
    /// 是否默认挂载内置隔离浏览器 MCP（由网关设置层同步）。
    pub browser_mcp_enabled: Arc<AtomicBool>,
    /// 可选的会话级额外 MCP 提供器（如父会话内置总控、后台任务与隔离浏览器 MCP）。
    pub extra_mcps: Arc<RwLock<Option<ExtraMcpProvider>>>,
    /// 可选的内置工具免审校验器（由 `team` 在装配层注入）。
    pub auto_approve_tool: Arc<RwLock<Option<ToolAutoApproveChecker>>>,
    pub background:
        Arc<std::sync::OnceLock<std::sync::Weak<crate::workspace::BackgroundTaskManager>>>,
    pub idle_exempt: Arc<RwLock<Option<IdleExemptProvider>>>,
    pub data_dir: PathBuf,
}

impl Engine {
    /// 逐级校验目录非软链并创建，防止 `<data_dir>/sessions` 被符号链接替换后逃逸出 `data_dir`。
    async fn ensure_real_subdir(dir: &Path) -> Result<(), SessionError> {
        match tokio::fs::symlink_metadata(dir).await {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => Ok(()),
            Ok(_) => Err(SessionError::InvalidInput(format!(
                "沙箱路径为符号链接或非目录: {}",
                dir.display()
            ))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::create_dir(dir)
                    .await
                    .or_else(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(|err| {
                        SessionError::Storage(format!("创建无项目沙箱目录失败: {err}"))
                    })?;
                let meta = tokio::fs::symlink_metadata(dir)
                    .await
                    .map_err(|err| SessionError::Storage(format!("校验沙箱目录失败: {err}")))?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(SessionError::InvalidInput(format!(
                        "沙箱路径为符号链接或非目录: {}",
                        dir.display()
                    )));
                }
                Ok(())
            }
            Err(err) => Err(SessionError::Storage(format!("校验沙箱目录失败: {err}"))),
        }
    }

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
        if owner_id.trim().is_empty()
            || owner_id == "."
            || owner_id == ".."
            || owner_id.contains('/')
            || owner_id.contains('\\')
            || owner_id.contains('\0')
        {
            return Err(SessionError::InvalidInput("会话沙箱目录标识无效".into()));
        }
        Self::ensure_real_subdir(&self.data_dir).await?;
        let sessions_dir = self.data_dir.join("sessions");
        Self::ensure_real_subdir(&sessions_dir).await?;
        let owner_dir = sessions_dir.join(owner_id);
        Self::ensure_real_subdir(&owner_dir).await?;
        let sandbox = owner_dir.join("workspace");
        Self::ensure_real_subdir(&sandbox).await?;
        let canon_data = tokio::fs::canonicalize(&self.data_dir)
            .await
            .map_err(|err| SessionError::Storage(format!("解析数据目录真实路径失败: {err}")))?;
        let canon_sandbox = tokio::fs::canonicalize(&sandbox)
            .await
            .map_err(|err| SessionError::Storage(format!("解析沙箱目录真实路径失败: {err}")))?;
        if !canon_sandbox.starts_with(&canon_data) {
            return Err(SessionError::InvalidInput(
                "无项目沙箱目录不能逃逸出数据目录".into(),
            ));
        }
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

    pub(super) async fn resolved_claude_cache_ttl_for(
        &self,
        provider: ProviderKind,
        is_child: bool,
    ) -> Option<ClaudeCacheTtlConfig> {
        if provider != ProviderKind::Claude {
            return None;
        }
        let cfg = *self.claude_cache_ttl.read().await;
        Some(if is_child {
            ClaudeCacheTtlConfig {
                main: cfg.subagent,
                subagent: cfg.subagent,
            }
        } else {
            cfg
        })
    }

    pub(super) async fn resolved_claude_cache_ttl(
        &self,
        session: &Session,
    ) -> Option<ClaudeCacheTtlConfig> {
        self.resolved_claude_cache_ttl_for(session.provider, session.parent_id.is_some())
            .await
    }

    /// 补上不落盘的运行态字段。调用方持有会话提交锁，读到的后台负载才不会晚于后续更新发出。
    pub(super) async fn enrich_session(&self, session: &mut Session) {
        self.enrich_sessions(std::slice::from_mut(session)).await;
    }

    pub(super) async fn enrich(&self, mut session: Session) -> Session {
        self.enrich_session(&mut session).await;
        session
    }

    pub(super) async fn enrich_sessions(&self, sessions: &mut [Session]) {
        {
            let policies = self.auto_compact.read().await;
            for session in &mut *sessions {
                crate::sessions::telemetry::apply_auto_compact_threshold(session, &policies);
            }
        }
        let Some(tasks) = self.background.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let loads = tasks
            .loads(
                sessions
                    .iter()
                    .filter(|s| !s.archived)
                    .map(|s| s.id.as_str()),
            )
            .await;
        for session in sessions {
            let load = loads.get(&session.id).copied().unwrap_or_default();
            session.active_bg_tasks = u32::try_from(load.active).unwrap_or(u32::MAX);
            session.running_commands = u32::try_from(load.commands).unwrap_or(u32::MAX);
        }
    }
}

pub(super) fn map_store(err: StoreError) -> SessionError {
    SessionError::Storage(err.to_string())
}

/// 新建会话还没有内存实例；后续变更统一由 LiveSession 的版本闸门提交。
pub(super) async fn persist_and_publish(
    engine: &Engine,
    session: &Session,
) -> Result<(), SessionError> {
    let event = Event::SessionUpdated {
        session: Box::new(engine.enrich(session.clone()).await),
    };
    let _guard = engine.publish_lock.lock().await;
    for saved in engine
        .store
        .save_session_events(session, vec![event])
        .await
        .map_err(map_store)?
    {
        let _ = engine.events.send(saved);
    }
    Ok(())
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
