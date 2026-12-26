//! 对话内协作内置 MCP 服务。
//!
//! 位于服务端上层，与 `gateway` 互不依赖，仅向下调用 `sessions` 与 `workspace` 公共底座。
//! 协作派工仅认 Hub 全局独立授权（`delegated_models`），待决子提问以 `sessions` 内存活跃态为唯一真源。

mod dedup;
mod events;
mod payload_cap;
mod prompts;
mod schema;
mod tools;
mod validate;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, Session};
use tokio::sync::{Mutex, Notify};

use crate::ServerError;
use crate::fs_util::ensure_runtime_subdir;
use crate::sessions::{ExtraMcpProvider, SessionManager, ToolAutoApproveChecker};
use crate::team::dedup::SpawnDedup;
use crate::workspace::loopback_mcp::{
    BridgeRequest, BridgeResponse, StdioBridgeConfig, TokenBook, arm_shutdown,
    run_stdio_mcp_bridge, serve_loopback_rpc, sweep_orphan_tokens,
};

/// 内置协作 MCP 保留名称（复用会话层唯一真源，禁止外部 MCP 冲突）。
use crate::sessions::TEAM_MCP_NAME;
/// 子会话待父会话回答提问的默认超时时长（90 秒无响应自动上报给人）。
const DEFAULT_ESCALATION_TIMEOUT: Duration = Duration::from_secs(90);

const RPC_TIMEOUT: Duration = Duration::from_secs(60);
const TITLE_PREVIEW_CHARS: usize = 32;
const TEAM_MCP_INSTRUCTIONS: &str = "MeshAgent multi-model delegation tools. Prefer mesh_team_* over built-in subagents for parallel, independent, or multi-model subtasks so the user can monitor, approve, and stop child sessions in the UI. Call mesh_team_list_models first, spawn via mesh_team_spawn_child, and collect results with mesh_team_read_child. Children run in separate provider conversations, so specify writable paths inside cwd or a shared folder rather than parent-private scratch/brain directories.";

pub(super) type QuestionKey = (String, String, i64);

pub(super) fn compact_inline(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::util::truncate_chars(&flat, max_chars)
}

#[derive(Default)]
pub(super) struct TeamTokens {
    book: TokenBook<()>,
    issued_parents: HashSet<String>,
}

/// 子会话归档后的轻量资源回收回调（由 `lib.rs` 注入，保持 `team` 不反向依赖 `gateway`）。
pub type ChildArchiveCleanupFn =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// 对话内协作协调器。
pub struct TeamCoordinator {
    sessions: Arc<SessionManager>,
    data_dir: PathBuf,
    rpc_addr: SocketAddr,
    /// 每个顶层父会话独立绑定的环回鉴权令牌（杜绝跨父会话越权与子会话冒充）。
    tokens: StdMutex<TeamTokens>,
    delegation_enabled: Arc<AtomicBool>,
    /// 串行化全局派工授权刷新，并记录会话侧最近已同步的 MCP 入口模式（`true` = `mesh_team`）。
    delegation_refresh: Mutex<bool>,
    /// `recover_after_lag` 单飞合并标记：防止广播滞后风暴并发重扫，同时确保滞后尾波补跑一次。
    lag_recovery_running: AtomicBool,
    lag_recovery_pending: AtomicBool,
    escalation_timeout: Duration,
    /// 仅记录已成功唤醒父会话的提问键，防止父轮次结束后重复唤醒同一待决提问。
    notified_questions: Mutex<HashSet<QuestionKey>>,
    /// 按提问去重记录已挂载 `escalation_timeout` 兜底定时器的提问键（含父忙碌暂缓唤醒期）。
    armed_escalations: Mutex<HashSet<QuestionKey>>,
    /// 按 `parent_id` 串行化提问唤醒与自动续跑，防止并发 `try_continue_parent` 抢跑或重复唤醒。
    parent_wake_locks: crate::util::KeyedLocks,
    /// 按 `parent_id` 串行化子会话槽位检查与占位，消除并发派工 TOCTOU。
    spawn_locks: crate::util::KeyedLocks,
    /// 记录按父会话维度正在创建/首轮派发中的 `child_id` 引用计数，避免并发同 `child_id` 退场时误删共享占位击穿上限。
    inflight_spawns: StdMutex<HashMap<String, HashMap<String, usize>>>,
    /// `mesh_team_spawn_child` 短期幂等去重缓存（原子占位 + 参数指纹校验，5 分钟 LRU）。
    dedup: SpawnDedup,
    /// 派发失败回收子会话时触发的外部资源清理回调（吊销 `bg_mcp`、停 `bg_tasks`、摘除 `web_preview`）。
    on_child_archived: StdMutex<Option<ChildArchiveCleanupFn>>,
    /// 持久停机闩锁：避免 `Notify::notify_waiters()` 先于监听/新派工到达而丢失停机信号（V50-360）。
    stopping: AtomicBool,
    shutdown: Arc<Notify>,
}

/// 在途子会话派发槽位守卫：离开作用域自动释放占位，确保成功或失败都不会泄漏名额。
pub(super) struct SpawnReservation {
    coord: Arc<TeamCoordinator>,
    parent_id: String,
    child_id: String,
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        let mut guard = crate::util::lock_unpoisoned(&self.coord.inflight_spawns);
        if let Some(map) = guard.get_mut(&self.parent_id) {
            if let Some(count) = map.get_mut(&self.child_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(&self.child_id);
                }
            }
            if map.is_empty() {
                guard.remove(&self.parent_id);
            }
        }
    }
}

impl TeamCoordinator {
    /// 启动协作协调器（本机环回 RPC 监听与事件循环）。
    pub async fn start(
        sessions: Arc<SessionManager>,
        data_dir: PathBuf,
    ) -> Result<Arc<Self>, ServerError> {
        let escalation_timeout = match std::env::var("MESHAGENT_TEAM_ESCALATION_SECS") {
            Ok(raw) => match raw.parse::<u64>() {
                Ok(secs) if secs > 0 => Duration::from_secs(secs),
                _ => {
                    tracing::warn!(
                        value = %raw,
                        "MESHAGENT_TEAM_ESCALATION_SECS 不是正整数，改用默认 {} 秒",
                        DEFAULT_ESCALATION_TIMEOUT.as_secs()
                    );
                    DEFAULT_ESCALATION_TIMEOUT
                }
            },
            Err(_) => DEFAULT_ESCALATION_TIMEOUT,
        };
        Self::start_with_escalation_timeout(sessions, data_dir, escalation_timeout).await
    }

    pub(crate) async fn start_with_escalation_timeout(
        sessions: Arc<SessionManager>,
        data_dir: PathBuf,
        escalation_timeout: Duration,
    ) -> Result<Arc<Self>, ServerError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|err| ServerError::Runtime(format!("绑定协作环回端口失败: {err}")))?;
        let rpc_addr = listener
            .local_addr()
            .map_err(|err| ServerError::Runtime(format!("读取协作环回端口失败: {err}")))?;
        // 令牌只存在于内存：清掉上次崩溃遗留的凭据文件；runtime 为软链等异常必须直接拒绝启动。
        let runtime_dir = ensure_runtime_subdir(&data_dir, None)
            .map_err(|err| ServerError::Runtime(format!("初始化协作运行时目录失败: {err}")))?;
        tokio::task::spawn_blocking(move || sweep_orphan_tokens(&runtime_dir, "team-"))
            .await
            .map_err(|err| ServerError::Runtime(format!("清扫协作遗留令牌失败: {err}")))?;
        // 先订阅再读取本地已保存配置（零 CLI 探测），绝不因慢厂商探测阻塞 Hub 启动与端口就绪。
        let event_rx = sessions.subscribe();
        let initial_enabled = sessions
            .has_configured_delegated_models()
            .await
            .unwrap_or(false);
        let coord = Arc::new(Self {
            sessions,
            data_dir,
            rpc_addr,
            tokens: StdMutex::new(TeamTokens::default()),
            delegation_enabled: Arc::new(AtomicBool::new(initial_enabled)),
            delegation_refresh: Mutex::new(initial_enabled),
            lag_recovery_running: AtomicBool::new(false),
            lag_recovery_pending: AtomicBool::new(false),
            escalation_timeout,
            notified_questions: Mutex::new(HashSet::new()),
            armed_escalations: Mutex::new(HashSet::new()),
            parent_wake_locks: crate::util::KeyedLocks::default(),
            spawn_locks: crate::util::KeyedLocks::default(),
            inflight_spawns: StdMutex::new(HashMap::new()),
            dedup: SpawnDedup::default(),
            on_child_archived: StdMutex::new(None),
            stopping: AtomicBool::new(false),
            shutdown: Arc::new(Notify::new()),
        });

        // 后台循环一律持弱引用，避免 Arc 强引用环使 Drop 不可达而泄漏端口与令牌文件。
        let rpc_stop = arm_shutdown(&coord.shutdown);
        let ev_stop = arm_shutdown(&coord.shutdown);
        let init_stop = arm_shutdown(&coord.shutdown);
        let rpc_weak = Arc::downgrade(&coord);
        tokio::spawn(async move {
            let handler = {
                let w = rpc_weak.clone();
                Arc::new(move |req: BridgeRequest| {
                    let w = w.clone();
                    async move {
                        let Some(c) = w.upgrade() else {
                            return BridgeResponse {
                                ok: false,
                                text: "协作服务已停止".into(),
                            };
                        };
                        match c.resolve_parent_by_token(&req.token) {
                            Some(parent_id) => {
                                match c.call_tool(&parent_id, &req.tool, &req.arguments).await {
                                    Ok(text) => BridgeResponse { ok: true, text },
                                    Err(text) => BridgeResponse { ok: false, text },
                                }
                            }
                            None => BridgeResponse {
                                ok: false,
                                text: "协作鉴权失败或会话令牌已失效".into(),
                            },
                        }
                    }
                })
            };
            serve_loopback_rpc(listener, rpc_stop, RPC_TIMEOUT, handler).await;
            if let Some(c) = rpc_weak.upgrade() {
                c.cleanup_all_tokens();
            }
        });

        let ev_weak = Arc::downgrade(&coord);
        tokio::spawn(async move {
            events::run_event_loop(ev_weak, event_rx, ev_stop).await;
        });

        // 已配置派工授权时，启动后异步校对各厂商真实可用性，避免阻塞监听就绪。
        if initial_enabled {
            let init_weak = Arc::downgrade(&coord);
            tokio::spawn(async move {
                let refresh = async move {
                    if let Some(c) = init_weak.upgrade() {
                        let _ = c.refresh_delegation().await;
                    }
                };
                tokio::select! {
                    _ = init_stop => {}
                    _ = refresh => {}
                }
            });
        }

        Ok(coord)
    }

    /// 注入子会话归档清理回调（由 `lib.rs` 装配，不触碰父会话的 `web_proxy`）。
    pub fn set_child_archive_cleanup(&self, cleanup: ChildArchiveCleanupFn) {
        *crate::util::lock_unpoisoned(&self.on_child_archived) = Some(cleanup);
    }

    pub(super) async fn cleanup_archived_child(&self, child_id: &str) {
        let cb = crate::util::lock_unpoisoned(&self.on_child_archived).clone();
        if let Some(cb) = cb {
            cb(child_id.to_owned()).await;
        }
    }

    /// 返回给 `SessionManager` 注入的会话级内置 MCP 提供器（供独立单测与集成测试复用）。
    pub fn extra_mcp_provider(self: &Arc<Self>) -> ExtraMcpProvider {
        let coord = Arc::clone(self);
        Arc::new(move |session: &Session, _cwd: &Path, _browser: bool| {
            coord.mcp_for_session(session)
        })
    }

    /// 返回给 `SessionManager` 注入的内置协作工具免审校验器（精确白名单，零跨层硬编码）。
    pub fn auto_approve_tool_checker(self: &Arc<Self>) -> ToolAutoApproveChecker {
        let enabled = Arc::clone(&self.delegation_enabled);
        Arc::new(move |session: &Session, name: &str| {
            schema::is_builtin_team_tool(session, name, enabled.load(Ordering::SeqCst))
        })
    }

    /// 串行刷新全局派工授权并在锁内读取最新配置；
    /// 仅在内置协作 MCP 挂载状态（有授权 ↔ 无授权）真实变化时触发会话重载。
    pub async fn refresh_delegation(&self) -> bool {
        let mut mounted_enabled = self.delegation_refresh.lock().await;
        let enabled = self.probe_delegation(*mounted_enabled).await;
        self.apply_delegation_flag(enabled);
        if *mounted_enabled != enabled {
            self.sessions.mark_all_mcp_dirty().await;
            *mounted_enabled = enabled;
        }
        enabled
    }

    /// 探测当前授权状态。已配置授权的厂商因探测瞬时失败（未得到结果）而整体为空时，
    /// 保留上一次授权状态（`previous`），避免瞬时抖动误拆已挂载的 `mesh_team`；
    /// 厂商明确不可用或授权已撤销则照常关闭。
    async fn probe_delegation(&self, previous: bool) -> bool {
        match self.sessions.delegated_models_with_probe_state().await {
            Ok((models, _)) if !models.is_empty() => true,
            Ok((_, false)) => false,
            Ok((_, true)) => {
                tracing::warn!(previous, "协作授权厂商探测暂未得到结果，保留上一次授权状态");
                previous
            }
            Err(err) => {
                tracing::warn!(previous, "刷新协作授权失败，保留上一次授权状态: {err}");
                previous
            }
        }
    }

    /// 工具异步查库发现结果与当前缓存不一致时，仅调度串行重刷收敛，
    /// 绝不直接拿未加锁的过期查询结果反向覆盖最新授权状态。
    pub(super) fn sync_delegation_flag(self: &Arc<Self>, enabled: bool) {
        if self.delegation_enabled.load(Ordering::SeqCst) == enabled {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let coord = Arc::clone(self);
            handle.spawn(async move {
                let _ = coord.refresh_delegation().await;
            });
        }
    }

    /// 在持有令牌簿锁期间原子更新授权标志；关闭全局授权时吊销全部已签发协作令牌。
    fn apply_delegation_flag(&self, enabled: bool) {
        let mut tokens = crate::util::lock_unpoisoned(&self.tokens);
        self.delegation_enabled.store(enabled, Ordering::SeqCst);
        if !enabled {
            tokens.book.revoke_all();
            tokens.issued_parents.clear();
        }
    }

    /// 仅对顶层未归档会话在开启全局派工授权时挂载 `mesh_team`；未授权或子会话均不挂载。
    pub fn mcp_for_session(&self, session: &Session) -> Vec<ExternalMcpServer> {
        if session.archived
            || session.parent_id.is_some()
            || !self.delegation_enabled.load(Ordering::SeqCst)
        {
            return Vec::new();
        }
        let Ok(exe) = std::env::current_exe() else {
            return Vec::new();
        };
        let Some(token_path) = self.ensure_session_token_file(&session.id) else {
            return Vec::new();
        };
        vec![ExternalMcpServer {
            name: TEAM_MCP_NAME.to_owned(),
            command: exe.to_string_lossy().into_owned(),
            args: vec![
                "mcp-bridge".to_owned(),
                "--addr".to_owned(),
                self.rpc_addr.to_string(),
                "--token-file".to_owned(),
                token_path.to_string_lossy().into_owned(),
            ],
            env: Vec::new(),
        }]
    }

    /// 为指定顶层父会话签发或复用独立令牌，并原子落盘至 `<data_dir>/runtime/`（`0o600`）。
    fn ensure_session_token_file(&self, parent_id: &str) -> Option<PathBuf> {
        let mut tokens = crate::util::lock_unpoisoned(&self.tokens);
        if !self.delegation_enabled.load(Ordering::SeqCst) {
            return None;
        }
        let runtime_dir = ensure_runtime_subdir(&self.data_dir, None).ok()?;
        let path = tokens.book.ensure(parent_id, &runtime_dir, "team-", ())?;
        tokens.issued_parents.insert(parent_id.to_owned());
        Some(path)
    }

    /// 按常量时间比对令牌反查其唯一绑定的 `parent_id`，防止任意伪造 `session_id` 或越权调用。
    fn resolve_parent_by_token(&self, candidate: &str) -> Option<String> {
        if candidate.is_empty() || !self.delegation_enabled.load(Ordering::SeqCst) {
            return None;
        }
        let tokens = crate::util::lock_unpoisoned(&self.tokens);
        tokens
            .book
            .resolve(candidate)
            .map(|(parent_id, _)| parent_id.to_owned())
    }

    /// 返回当前已签发令牌的父会话 ID 快照（供事件滞后恢复差集清理残留凭据文件）。
    pub(super) fn issued_token_parents(&self) -> Vec<String> {
        crate::util::lock_unpoisoned(&self.tokens)
            .issued_parents
            .iter()
            .cloned()
            .collect()
    }

    /// 父会话归档时立即吊销其独立令牌、清理去重缓存并删除磁盘凭据文件。
    pub(super) fn revoke_session_token(&self, parent_id: &str) {
        self.dedup.remove_session(parent_id);
        let mut tokens = crate::util::lock_unpoisoned(&self.tokens);
        tokens.book.revoke(parent_id);
        tokens.issued_parents.remove(parent_id);
    }

    /// 停机或析构时回收全部由本实例签发的私有令牌文件。
    pub fn cleanup_all_tokens(&self) {
        let mut tokens = crate::util::lock_unpoisoned(&self.tokens);
        tokens.book.revoke_all();
        tokens.issued_parents.clear();
    }

    /// 为并发派发（`spawn_child` / `send_to_child` / 代答提问）串行检查并预留运行槽位，
    /// 按运行中子会话与在途槽位去重并集计数，消除 TOCTOU 击穿并发上限。
    pub(super) async fn reserve_spawn_slot(
        self: &Arc<Self>,
        parent_id: &str,
        child_id: &str,
    ) -> Result<SpawnReservation, String> {
        if self.is_stopping() {
            return Err("协作服务正在关闭，拒绝新派工".into());
        }
        let lock = self.spawn_locks.get_or_create(parent_id);
        let result = {
            let _guard = lock.lock().await;
            let running = self
                .sessions
                .running_child_ids(parent_id)
                .await
                .map_err(|err| err.to_string())?;
            let mut inflight = crate::util::lock_unpoisoned(&self.inflight_spawns);
            let entry = inflight.entry(parent_id.to_owned()).or_default();
            let already_counted =
                entry.contains_key(child_id) || running.iter().any(|id| id == child_id);
            let active_count = entry
                .keys()
                .map(String::as_str)
                .chain(running.iter().map(String::as_str))
                .collect::<HashSet<_>>()
                .len();
            if !already_counted && active_count >= SessionManager::MAX_RUNNING_CHILDREN {
                if entry.is_empty() {
                    inflight.remove(parent_id);
                }
                Err(format!(
                    "父会话同时运行的子会话已达上限 {}，请等待部分子会话完成后再创建",
                    SessionManager::MAX_RUNNING_CHILDREN
                ))
            } else {
                *entry.entry(child_id.to_owned()).or_insert(0) += 1;
                Ok(SpawnReservation {
                    coord: Arc::clone(self),
                    parent_id: parent_id.to_owned(),
                    child_id: child_id.to_owned(),
                })
            }
        };
        drop(lock);
        self.spawn_locks.prune(parent_id);
        result
    }

    pub(super) async fn try_arm_escalation(&self, key: QuestionKey) -> bool {
        self.armed_escalations.lock().await.insert(key)
    }

    pub(super) async fn clear_question_key(&self, key: &QuestionKey) {
        self.notified_questions.lock().await.remove(key);
        self.armed_escalations.lock().await.remove(key);
    }

    pub(super) async fn clear_notified_for_child(&self, child_id: &str) {
        self.notified_questions
            .lock()
            .await
            .retain(|(cid, _, _)| cid != child_id);
        self.armed_escalations
            .lock()
            .await
            .retain(|(cid, _, _)| cid != child_id);
    }

    /// 仅清理指定子会话已不再活跃的去重键，保留仍存活的 `deferred` 提问记录以避免重复唤醒与重挂超时器。
    pub(super) async fn prune_notified_for_child(&self, child_id: &str) {
        let prev_keys: HashSet<QuestionKey> = self
            .snapshot_question_keys()
            .await
            .into_iter()
            .filter(|(cid, _, _)| cid == child_id)
            .collect();
        if prev_keys.is_empty() {
            return;
        }
        let active: HashSet<QuestionKey> = self
            .sessions
            .list_collab_pending_questions(None)
            .await
            .into_iter()
            .filter(|q| q.child_id == child_id)
            .map(|q| (q.child_id, q.request_id, q.created_at))
            .collect();
        self.retain_notified_questions(&prev_keys, &active).await;
    }

    pub(super) async fn remove_notified_question(&self, child_id: &str, request_id: &str) {
        self.notified_questions
            .lock()
            .await
            .retain(|(cid, rid, _)| cid != child_id || rid != request_id);
        self.armed_escalations
            .lock()
            .await
            .retain(|(cid, rid, _)| cid != child_id || rid != request_id);
    }

    /// 快照当前已记录的提问去重键集合（供滞后恢复在查询真源前取快照，避免误删并发新写入键）。
    pub(super) async fn snapshot_question_keys(&self) -> HashSet<QuestionKey> {
        let mut keys = self.notified_questions.lock().await.clone();
        keys.extend(self.armed_escalations.lock().await.iter().cloned());
        keys
    }

    /// 清空全部提问去重键（全局派工授权关闭时调用）。
    pub(super) async fn clear_all_question_keys(&self) {
        self.notified_questions.lock().await.clear();
        self.armed_escalations.lock().await.clear();
    }

    /// 广播滞后恢复时仅剔除「查询前已存在但当前不再活跃」的过期键（`prev_keys \ active`），
    /// 绝不误删查询期间并发新写入的提问键。
    pub(super) async fn retain_notified_questions(
        &self,
        prev_keys: &HashSet<QuestionKey>,
        active: &HashSet<QuestionKey>,
    ) {
        self.notified_questions
            .lock()
            .await
            .retain(|key| !prev_keys.contains(key) || active.contains(key));
        self.armed_escalations
            .lock()
            .await
            .retain(|key| !prev_keys.contains(key) || active.contains(key));
    }

    /// 供内部测试或协作桥接直接调用工具入口。
    pub async fn call_tool(
        self: &Arc<Self>,
        parent_id: &str,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<String, String> {
        tools::call_tool(self, parent_id, tool, args).await
    }

    /// 返回本机协作 MCP 回环监听端口（供 SSRF 禁访端口表注册，V50-946）。
    pub fn listen_port(&self) -> u16 {
        self.rpc_addr.port()
    }

    /// 判断协作协调器是否已进入停机流程（V50-360）。
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// 先置位持久停机闩锁，再广播停机通知并清理令牌（V50-360）。
    pub fn begin_shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.shutdown.notify_waiters();
        self.cleanup_all_tokens();
    }

    /// 返回可用于统一停机的通知句柄。
    pub fn shutdown_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.shutdown)
    }

    /// 停止协作后台监听并清理运行时令牌文件。
    pub fn shutdown(&self) {
        self.begin_shutdown();
    }
}

impl Drop for TeamCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 运行 `mesh-server mcp-bridge` 标准 stdio MCP 桥接循环，直到父 Agent 关闭 stdin。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    run_stdio_mcp_bridge(
        addr,
        token,
        StdioBridgeConfig {
            server_name: TEAM_MCP_NAME,
            instructions: TEAM_MCP_INSTRUCTIONS,
            tools: schema::tool_definitions(),
            timeout: RPC_TIMEOUT,
            service_label: "协作",
        },
    )
    .await
}

#[cfg(test)]
mod tests;
