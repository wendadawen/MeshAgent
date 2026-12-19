//! MeshAgent 电脑端后台主服务（Mac / Windows / Linux 通用）。
//!
//! 内部严格三层单向无环：
//! - 底座：`storage`、`workspace`（互不依赖）；
//! - 核心：`sessions`（仅依赖 `storage` 与 `providers` 抽象接口）；
//! - 上层：`gateway` 与 `team`（互不调用，仅向下组装）。

pub mod fs_util;
pub mod gateway;
pub mod logging;
pub mod sessions;
pub mod storage;
pub mod team;
pub(crate) mod util;
pub mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::ServerInfo;
use mesh_providers::{AgyDriver, ClaudeDriver, CodexDriver, MockDriver, ProviderRegistry};
use thiserror::Error;
use tokio::sync::{Notify, oneshot};

use crate::fs_util::{DataDirLock, acquire_data_dir_lock};
use crate::gateway::{GatewayConfig, GatewayDeps};
use crate::sessions::{SessionError, SessionManager};
use crate::storage::SqliteStore;
use crate::team::TeamCoordinator;
use crate::workspace::{
    BackgroundTaskManager, BgMcpServer, LocalFileSystem, LocalGitOps, WebCdpProxy,
    WebPreviewManager, is_safe_bg_tool,
};

/// 优雅停机外层等待预算：大于并发停机阶段中浏览器（最长约 8 秒）与会话（3 秒）的单阶段回收上限。
const SHUTDOWN_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 服务端启动与运行错误。
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("存储初始化失败: {0}")]
    Storage(String),
    #[error("传输层监听失败: {0}")]
    Transport(String),
    #[error("服务运行异常: {0}")]
    Runtime(String),
}

/// 启动时确定可用驱动；纯模拟测试不得触发本机 CLI 探测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverSet {
    Native,
    NativeAndMock,
    MockOnly,
}

/// 启动后台服务的配置参数。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 监听地址（默认 `0.0.0.0:39771`，测试可传 `127.0.0.1:0` 自动分配端口）。
    pub bind_addr: String,
    /// 本地数据目录（存放 SQLite 数据库、日志、服务发现与首次配对码文件）。
    pub data_dir: PathBuf,
    /// Hub 默认名称（未在 Hub 设置里改过名时使用，默认取电脑名）。
    pub node_name: String,
    pub drivers: DriverSet,
}

/// 已启动的后台服务句柄（支持获取真实监听地址、等待停止请求与优雅关闭）。
pub struct ServerHandle {
    pub listen_addr: String,
    pub ws_url: String,
    pub pub_key: String,
    pub info: ServerInfo,
    bg_shutdown: Arc<BackgroundTaskManager>,
    stop_request: Arc<Notify>,
    shutdown_notifiers: Vec<Arc<Notify>>,
    on_shutdown: Vec<Box<dyn FnOnce() + Send>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    done_rx: Option<oneshot::Receiver<()>>,
    discovery_path: Option<PathBuf>,
    discovery_done: Arc<std::sync::atomic::AtomicBool>,
    pid: u32,
    pub(crate) data_lock: Option<DataDirLock>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

impl ServerHandle {
    /// 获取当前 Hub 正在运行的后台任务管理器引用（供真实链路集成测试核验任务闸门状态）。
    pub fn bg_tasks(&self) -> &Arc<BackgroundTaskManager> {
        &self.bg_shutdown
    }

    /// 等待任意已配对 Link 发出「停止 Hub」请求。
    pub async fn stop_requested(&self) {
        self.stop_request.notified().await;
    }

    fn begin_shutdown(&mut self) {
        self.bg_shutdown.begin_shutdown();
        for stop in self.shutdown_notifiers.drain(..) {
            stop.notify_waiters();
        }
        for hook in self.on_shutdown.drain(..) {
            hook();
        }
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    fn cleanup_discovery(&mut self) {
        self.discovery_done
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(path) = self.discovery_path.take() {
            gateway::remove_discovery_if_owned(&path, self.pid);
        }
    }

    fn release_data_lock(&mut self) {
        drop(self.data_lock.take());
    }

    /// 通知后台服务停止，回收运行时凭据、清理服务发现文件并立即释放数据目录独占锁。
    pub fn shutdown(mut self) {
        self.begin_shutdown();
        self.bg_shutdown.drain_snapshot_writes();
        self.cleanup_discovery();
        self.release_data_lock();
    }

    /// 异步等待监听关闭与全部组件并发优雅回收（最多 10 秒），清理完成后立即释放数据目录独占锁。
    pub async fn shutdown_async(mut self) {
        self.begin_shutdown();
        if let Some(done) = self.done_rx.take()
            && !matches!(
                tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, done).await,
                Ok(Ok(()))
            )
        {
            self.bg_shutdown.drain_snapshot_writes();
        }
        self.cleanup_discovery();
        self.release_data_lock();
    }
}

/// 唯一装配入口：先抢占数据目录独占锁，再组装存储、工作区、厂商驱动、会话引擎与网关并开始监听。
pub async fn start_server(config: ServerConfig) -> Result<ServerHandle, ServerError> {
    mesh_execution::raise_nofile_limit();
    let data_lock = acquire_data_dir_lock(&config.data_dir).map_err(ServerError::Runtime)?;
    let store = Arc::new(
        SqliteStore::open(&config.data_dir)
            .await
            .map_err(|err| ServerError::Storage(err.to_string()))?,
    );
    let enable_mock = config.drivers != DriverSet::Native;
    let fs = Arc::new(LocalFileSystem::with_data_dir(config.data_dir.clone()));
    let git: Arc<dyn workspace::GitOps> =
        Arc::new(LocalGitOps::with_data_dir(config.data_dir.clone()));
    let mut providers = ProviderRegistry::with_cache_dir(config.data_dir.clone());
    if config.drivers != DriverSet::MockOnly {
        providers.register(Arc::new(CodexDriver::new()));
        providers.register(Arc::new(ClaudeDriver::new()));
        providers.register(Arc::new(AgyDriver::new()));
    }
    if enable_mock {
        providers.register(Arc::new(MockDriver::new()));
    }
    let providers = Arc::new(providers);
    if config.drivers != DriverSet::MockOnly {
        providers.spawn_background_refresh();
    }
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn storage::Store>,
        Arc::clone(&providers),
        config.data_dir.clone(),
    ));
    let team = TeamCoordinator::start(Arc::clone(&sessions), config.data_dir.clone()).await?;
    let (ephemeral_tx, _) = tokio::sync::broadcast::channel(512);
    let bg_tasks = BackgroundTaskManager::new(ephemeral_tx.clone(), config.data_dir.clone());
    let sessions_for_wake = Arc::clone(&sessions);
    bg_tasks.set_wake_callback(Arc::new(move |notice| {
        let s = Arc::clone(&sessions_for_wake);
        Box::pin(async move {
            match s.send_system_message(&notice.session_id, notice.message).await {
                Ok(_) => Ok(()),
                Err(SessionError::Archived | SessionError::NotFound(_)) => {
                    tracing::info!(session_id = %notice.session_id, "会话已归档或不存在，结束后台任务唤醒投递");
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            }
        })
    }));
    let bg_mcp = match BgMcpServer::start(Arc::clone(&bg_tasks), config.data_dir.clone()).await {
        Ok(srv) => srv,
        Err(err) => {
            team.shutdown_handle().notify_waiters();
            tokio::join!(bg_tasks.shutdown(), sessions.shutdown_all());
            team.cleanup_all_tokens();
            return Err(ServerError::Runtime(err));
        }
    };
    let web_preview = WebPreviewManager::new(config.data_dir.clone(), ephemeral_tx.clone());
    let web_proxy = match WebCdpProxy::start(web_preview.clone()).await {
        Ok(proxy) => proxy,
        Err(err) => {
            team.shutdown_handle().notify_waiters();
            tokio::join!(bg_tasks.shutdown(), sessions.shutdown_all());
            team.cleanup_all_tokens();
            bg_mcp.cleanup_all_tokens();
            return Err(ServerError::Runtime(err.to_string()));
        }
    };

    let bg_mcp_for_team = Arc::clone(&bg_mcp);
    let bg_tasks_for_team = Arc::clone(&bg_tasks);
    let web_preview_for_team = web_preview.clone();
    team.set_child_archive_cleanup(Arc::new(move |child_id| {
        let bg_mcp = Arc::clone(&bg_mcp_for_team);
        let bg_tasks = Arc::clone(&bg_tasks_for_team);
        let web_preview = web_preview_for_team.clone();
        Box::pin(async move {
            gateway::workspace::cleanup_child_resources(
                &bg_mcp,
                &bg_tasks,
                &web_preview,
                &child_id,
            )
            .await;
        })
    }));

    let team_for_mcp = Arc::clone(&team);
    let bg_for_mcp = Arc::clone(&bg_mcp);
    let proxy_for_mcp = Arc::clone(&web_proxy);
    let data_dir_for_mcp = config.data_dir.clone();
    sessions
        .set_extra_mcp_provider(Arc::new(move |session, cwd, browser_mcp_enabled| {
            let mut list = team_for_mcp.mcp_for_session(session);
            if !enable_mock {
                if let Some(bg_server) = bg_for_mcp.mcp_for_session(&session.id, cwd.to_path_buf())
                {
                    list.push(bg_server);
                }
                let owner_id = session.parent_id.as_deref().unwrap_or(&session.id);
                if browser_mcp_enabled
                    && let Some(browser_server) =
                        proxy_for_mcp.mcp_for_owner(owner_id, &data_dir_for_mcp)
                {
                    list.push(browser_server);
                }
            }
            list
        }))
        .await;
    let team_auto = team.auto_approve_tool_checker();
    sessions
        .set_auto_approve_tool(Arc::new(move |session, name| {
            team_auto(session, name) || is_safe_bg_tool(name)
        }))
        .await;

    let team_cleanup = Arc::clone(&team);
    let bg_cleanup = Arc::clone(&bg_mcp);
    let proxy_cleanup = Arc::clone(&web_proxy);
    let handle = gateway::serve(
        GatewayConfig {
            bind_addr: config.bind_addr,
            data_dir: config.data_dir,
            node_name: config.node_name,
        },
        GatewayDeps {
            store: Arc::clone(&store) as Arc<dyn storage::Store>,
            fs,
            git,
            providers,
            sessions: Arc::clone(&sessions),
            ephemeral_tx,
            web_preview,
            web_proxy: Some(Arc::clone(&web_proxy)),
            bg_tasks: Arc::clone(&bg_tasks),
            bg_mcp: Arc::clone(&bg_mcp),
            shutdown_notifiers: vec![team.shutdown_handle(), web_proxy.shutdown_handle()],
            on_shutdown: vec![
                Box::new(move || team_cleanup.cleanup_all_tokens()),
                Box::new(move || bg_cleanup.cleanup_all_tokens()),
                Box::new(move || proxy_cleanup.cleanup_all_tokens()),
            ],
        },
    )
    .await;
    match handle {
        Ok(mut server) => {
            server.data_lock = Some(data_lock);
            Ok(server)
        }
        Err(err) => {
            // 恢复期可能已启动驱动；监听失败同样必须并发停止它们，避免下一次启动与旧实例同时写盘。
            team.shutdown_handle().notify_waiters();
            web_proxy.shutdown_handle().notify_waiters();
            tokio::join!(bg_tasks.shutdown(), sessions.shutdown_all());
            team.cleanup_all_tokens();
            bg_mcp.cleanup_all_tokens();
            web_proxy.cleanup_all_tokens();
            drop(data_lock);
            Err(err)
        }
    }
}

/// 供 `mesh-server mcp-bridge` 子命令调用的统一入口，避免 `main.rs` 直调 `team` 深层内部模块。
pub async fn run_mcp_bridge(addr: &str, token: &str) -> Result<(), String> {
    team::run_mcp_bridge(addr, token).await
}

/// 供 `mesh-server bg-mcp` 子命令调用的统一入口：向各家 Agent 暴露 `mesh_bg` 后台托管与定时唤醒能力。
pub async fn run_bg_mcp(addr: &str, token: &str) -> Result<(), String> {
    workspace::run_bg_mcp(addr, token).await
}

/// 供 `mesh-server browser-mcp` 子命令调用的统一入口：对外暴露标准 `@playwright/mcp`，经 Hub 回环 CDP 代理操作隔离 Chrome。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: &str) -> Result<(), String> {
    workspace::browser_mcp::run_browser_mcp(data_dir, cdp_endpoint).await
}

/// 运行期解析服务端对外汇报的应用版本号（与内部 crate 固定版本解耦，避免改发版号触发全仓重编）。
/// 优先级：`MESHAGENT_APP_VERSION` 环境变量 -> 同应用包 `../Info.plist` -> 源码仓根 `Cargo.toml` -> 编译期兜底。
pub fn server_version() -> String {
    if let Ok(raw) = std::env::var("MESHAGENT_APP_VERSION") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(plist_path) = exe
            .parent()
            .and_then(Path::parent)
            .map(|contents| contents.join("Info.plist"))
        && let Ok(plist) = std::fs::read_to_string(plist_path)
        && let Some(ver) = parse_plist_short_version(&plist)
    {
        return ver;
    }
    if let Some(root_cargo) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("Cargo.toml"))
        && let Ok(manifest) = std::fs::read_to_string(root_cargo)
        && let Some(ver) = parse_workspace_release_version(&manifest)
    {
        return ver;
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

fn parse_plist_short_version(plist: &str) -> Option<String> {
    let after_key = plist.split_once("<key>CFBundleShortVersionString</key>")?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let value = after_open.split_once("</string>")?.0.trim();
    (!value.is_empty() && !value.contains('<')).then(|| value.to_owned())
}

fn parse_workspace_release_version(manifest: &str) -> Option<String> {
    let mut in_section = false;
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            in_section = line == "[workspace.metadata.meshagent]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let quoted = after_eq.trim();
                if let Some(inner) = quoted.strip_prefix('"')
                    && let Some((ver, _)) = inner.split_once('"')
                {
                    let ver = ver.trim();
                    if !ver.is_empty() {
                        return Some(ver.to_owned());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod version_tests {
    use super::{parse_plist_short_version, parse_workspace_release_version};

    #[test]
    fn parses_macos_info_plist_short_version() {
        let xml = r#"
<dict>
  <key>CFBundleName</key>
  <string>MeshAgent</string>
  <key>CFBundleShortVersionString</key>
  <string>0.7.16</string>
</dict>
"#;
        assert_eq!(parse_plist_short_version(xml).as_deref(), Some("0.7.16"));
        assert_eq!(parse_plist_short_version("<dict></dict>"), None);
    }

    #[test]
    fn parses_workspace_metadata_release_version() {
        let toml = r#"
[workspace.package]
version = "0.1.0"

[workspace.metadata.meshagent]
version = "0.7.16"

[workspace.dependencies]
version = "9.9.9"
"#;
        assert_eq!(
            parse_workspace_release_version(toml).as_deref(),
            Some("0.7.16")
        );
    }
}
