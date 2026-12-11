//! 网页标签后端：Hub 宿主机真实 Chrome 浏览器实况（自动发现/按需拉起 + 多标签页 + CDP screencast 无锁共控）。
//!
//! 严格安全边界：CDP 调试端口严格限定本机回环；零内置浏览器内核，直接复用宿主机 Chrome 与标准外部 MCP 协同。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use chrono::Utc;
use mesh_protocol::{
    CdpTargetInfo, Event, EventEnvelope, WebBrowserInfo, WebCdpInputEvent, WebCdpNavAction,
};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    ManagedBrowser, cdp_close_tab, cdp_create_tab, discover_existing_cdp, launch_managed_browser,
    probe_cdp_port,
};
use crate::workspace::web_cdp::{CdpViewport, parse_cdp_target};
use crate::workspace::web_http::{
    HTTP_TIMEOUT, loopback_http_get, normalize_loopback_ws_url, validate_cdp_navigate_url,
};
use crate::workspace::web_stream::{CdpControl, CdpLoopExit, run_cdp_loop};
use crate::workspace::web_tabs::TabOwnership;

const MAX_CDP_PER_SESSION: usize = 4;
const MAX_CDP_GLOBAL: usize = 16;
type CdpSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[path = "web_recovery.rs"]
mod recovery;

async fn connect_cdp_socket(url: &str) -> Result<CdpSocket, WorkspaceError> {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(16 * 1024 * 1024);
    config.max_frame_size = Some(16 * 1024 * 1024);
    tokio::time::timeout(
        HTTP_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(url, Some(config), false),
    )
    .await
    .map_err(|_| WorkspaceError::BrowserConnection("连接浏览器实况超时".into()))?
    .map(|(socket, _)| socket)
    .map_err(|err| WorkspaceError::BrowserConnection(format!("连接浏览器实况失败: {err}")))
}

struct CdpSessionHandle {
    generation: u64,
    session_id: String,
    owner_id: String,
    ctrl_tx: mpsc::Sender<CdpControl>,
}

/// 宿主机浏览器与 CDP 实况推流管理器。
#[derive(Clone)]
pub struct WebPreviewManager {
    data_dir: PathBuf,
    browser: Arc<Mutex<Option<ManagedBrowser>>>,
    last_port: Arc<AtomicU16>,
    cdp_tabs: Arc<Mutex<HashMap<String, CdpSessionHandle>>>,
    tab_owners: Arc<Mutex<TabOwnership>>,
    next_gen: Arc<AtomicU64>,
    last_recover_ms: Arc<AtomicU64>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl WebPreviewManager {
    pub fn new(data_dir: PathBuf, ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        let owners = TabOwnership::load(&data_dir);
        Self {
            data_dir,
            browser: Arc::new(Mutex::new(None)),
            last_port: Arc::new(AtomicU16::new(0)),
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            tab_owners: Arc::new(Mutex::new(owners)),
            next_gen: Arc::new(AtomicU64::new(1)),
            last_recover_ms: Arc::new(AtomicU64::new(0)),
            ephemeral_tx,
        }
    }

    /// 确保宿主机 Chrome 实况浏览器就绪：复用共享登录态，并按根会话返回隔离后的专属标签页列表。
    pub async fn ensure_browser(
        &self,
        owner_id: Option<&str>,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut guard = self.browser.lock().await;
        let (port, browser_name, managed) = if let Some(b) = guard.as_mut()
            && b.is_running()
        {
            let port = b.port;
            let Some(name) = probe_cdp_port(port).await else {
                drop(guard);
                self.recover_unhealthy_headless_browser(owner_id.unwrap_or(""), port, "")
                    .await;
                return Err(WorkspaceError::BrowserConnection(
                    "浏览器正在恢复，请重试连接".into(),
                ));
            };
            (port, name, true)
        } else {
            if let Some(mut stale) = guard.take() {
                stale.shutdown().await;
            }
            if let Some((port, name)) = discover_existing_cdp().await {
                (port, name, false)
            } else {
                match launch_managed_browser(&self.data_dir).await {
                    Ok(launched) => {
                        let info = (launched.port, launched.name.clone(), true);
                        *guard = Some(launched);
                        info
                    }
                    Err(err) => match recovery::discover_after_launch_race().await {
                        Some((port, name)) => (port, name, false),
                        None => return Err(err),
                    },
                }
            }
        };
        drop(guard);
        self.last_port.store(port, Ordering::Relaxed);

        let targets = self.ensure_owner_targets(port, owner_id).await?;
        Ok(WebBrowserInfo {
            port,
            cdp_url: format!("http://127.0.0.1:{port}"),
            browser_name,
            managed,
            targets,
        })
    }

    async fn ensure_owner_targets(
        &self,
        port: u16,
        owner_id: Option<&str>,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let all_targets = self.raw_cdp_targets(port).await?;
        let mut targets = self
            .tab_owners
            .lock()
            .await
            .sync_and_filter(&all_targets, owner_id);
        if targets.is_empty() {
            if let Some(owner) = owner_id
                && let Some(claimed) = self
                    .tab_owners
                    .lock()
                    .await
                    .claim_unowned_blank(&all_targets, owner)
            {
                targets.push(claimed);
            } else {
                targets.push(self.cdp_new_tab(port, None, owner_id).await?);
            }
        }
        Ok(targets)
    }

    /// 在宿主机浏览器中新建标签页并归属至指定根会话。
    pub async fn cdp_new_tab(
        &self,
        port: u16,
        url: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let item = cdp_create_tab(port, url).await?;
        let target = parse_cdp_target(&item)
            .ok_or_else(|| WorkspaceError::Io("新建标签页未返回有效的 CDP 调试地址".into()))?;
        if let Some(owner) = owner_id {
            self.tab_owners.lock().await.register(&target.id, owner);
            self.notify_targets_changed(owner, Some(target.id.clone()));
        }
        Ok(target)
    }

    /// 关闭宿主机浏览器中的指定标签页并清理归属记录。
    pub async fn cdp_close_tab(&self, port: u16, target_id: &str) -> Result<(), WorkspaceError> {
        let prev_owner = self.tab_owners.lock().await.remove(target_id);
        let res = cdp_close_tab(port, target_id).await;
        if let Some(owner) = prev_owner {
            self.notify_targets_changed(&owner, None);
        }
        res
    }

    /// 向前端广播指定根会话的标签页变更（驱动右侧「网页」实时刷新并跟进 Agent 正在操作的页面）。
    pub(super) fn notify_targets_changed(&self, owner_id: &str, active_target_id: Option<String>) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(owner_id.to_owned()),
            event: Event::WebTargetsChanged {
                owner_id: owner_id.to_owned(),
                active_target_id,
            },
        });
    }

    pub(super) async fn browser_version_json(&self, port: u16) -> Result<Value, WorkspaceError> {
        let (status, _, bytes) =
            loopback_http_get("127.0.0.1", "127.0.0.1", port, "/json/version").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP /json/version 返回状态码 {status}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 版本信息失败: {err}")))
    }

    pub(super) async fn proxy_owner_of(&self, target_id: &str) -> Option<String> {
        self.tab_owners
            .lock()
            .await
            .owner_of(target_id)
            .map(str::to_owned)
    }

    pub(super) async fn proxy_register_target(&self, target_id: &str, owner_id: &str) {
        self.tab_owners.lock().await.register(target_id, owner_id);
    }

    pub(super) async fn proxy_remove_target(&self, target_id: &str) {
        let _ = self.tab_owners.lock().await.remove(target_id);
    }

    pub(super) async fn proxy_claim_page(
        &self,
        target_id: &str,
        opener_id: Option<&str>,
        owner_id: &str,
        creating: bool,
    ) -> (bool, bool) {
        self.tab_owners
            .lock()
            .await
            .claim_proxy_page(target_id, opener_id, owner_id, creating)
    }

    /// 仅用于真机集成测试：绑定指定隔离 Chrome 端口，避免触碰宿主机正在使用的 9222 浏览器。
    #[cfg(test)]
    pub(super) async fn attach_managed_for_test(&self, browser: ManagedBrowser) {
        self.last_port.store(browser.port, Ordering::Relaxed);
        *self.browser.lock().await = Some(browser);
    }

    /// 根会话归档时关闭其名下全部标签页（子会话归档不调用此方法，避免影响父会话共享标签）。
    pub async fn close_tabs_for_owner(&self, owner_id: &str) {
        let ids = self.tab_owners.lock().await.take_owner_tabs(owner_id);
        let port = self.last_port.load(Ordering::Relaxed);
        if port == 0 {
            return;
        }
        for tid in ids {
            let _ = cdp_close_tab(port, &tid).await;
        }
    }

    /// Hub 退出时优雅关闭由 MeshAgent 托管拉起的浏览器子进程。
    pub async fn shutdown_all(&self) {
        let handles: Vec<CdpSessionHandle> = {
            let mut map = self.cdp_tabs.lock().await;
            map.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            let _ = h.ctrl_tx.send(CdpControl::Detach).await;
        }
        if let Some(mut b) = self.browser.lock().await.take() {
            b.shutdown().await;
        }
    }

    /// 查询 Hub 本机 CDP 调试端口上的页面列表（传入 `owner_id` 时仅返回归属该根会话的标签页）。
    pub async fn cdp_targets(
        &self,
        port: u16,
        owner_id: Option<&str>,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let live = self.raw_cdp_targets(port).await?;
        Ok(self
            .tab_owners
            .lock()
            .await
            .sync_and_filter(&live, owner_id))
    }

    async fn raw_cdp_targets(&self, port: u16) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        if port == 0 {
            return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
        }
        let (status, _, bytes) =
            loopback_http_get("127.0.0.1", "127.0.0.1", port, "/json/list").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP 端口 {port} 返回状态码 {status}"
            )));
        }
        let list: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
        Ok(list.iter().filter_map(parse_cdp_target).collect())
    }

    async fn connect_target_socket(
        &self,
        owner_id: &str,
        safe_ws: &str,
        endpoint: &Uri,
    ) -> Result<CdpSocket, WorkspaceError> {
        let first_error = match connect_cdp_socket(safe_ws).await {
            Ok(socket) => return Ok(socket),
            Err(err) => err,
        };
        let Some(port) = endpoint.port_u16() else {
            return Err(first_error);
        };
        let Some(target_id) = endpoint.path().strip_prefix("/devtools/page/") else {
            return Err(first_error);
        };
        // Chrome 的页面调试连接可能在载入或恢复时暂时拒绝，先从当前会话的真实页面清单重新确认目标。
        let live = match self.cdp_targets(port, Some(owner_id)).await {
            Ok(targets) => targets,
            Err(_) => {
                self.recover_unhealthy_headless_browser(owner_id, port, target_id)
                    .await;
                return Err(first_error);
            }
        };
        let Some(target) = live.iter().find(|item| item.id == target_id) else {
            self.notify_targets_changed(owner_id, None);
            return Err(WorkspaceError::BrowserConnection(
                "网页标签已关闭或浏览器已重启，请重新连接".into(),
            ));
        };
        let current_ws = normalize_loopback_ws_url(&target.ws_url)?;
        if current_ws
            .parse::<Uri>()
            .ok()
            .and_then(|uri| uri.port_u16())
            != Some(port)
        {
            return Err(first_error);
        }
        match connect_cdp_socket(&current_ws).await {
            Ok(socket) => Ok(socket),
            Err(err) => {
                self.recover_unhealthy_headless_browser(owner_id, port, target_id)
                    .await;
                Err(err)
            }
        }
    }

    /// 附着指定 CDP 页面并开启按需高清 screencast 推流（自动按客户端视口重排并带代际防竞争清理）。
    pub async fn cdp_attach(
        &self,
        session_id: &str,
        owner_id: &str,
        tab_id: &str,
        ws_url: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        let safe_ws = normalize_loopback_ws_url(ws_url)?;
        let endpoint = safe_ws
            .parse::<Uri>()
            .map_err(|_| WorkspaceError::InvalidPath("浏览器调试地址无效".into()))?;
        let port = endpoint
            .port_u16()
            .ok_or_else(|| WorkspaceError::InvalidPath("浏览器调试端口无效".into()))?;
        let target_id = endpoint
            .path()
            .strip_prefix("/devtools/page/")
            .unwrap_or("")
            .to_owned();
        self.cdp_detach(tab_id).await;

        {
            let map = self.cdp_tabs.lock().await;
            if map.len() >= MAX_CDP_GLOBAL {
                return Err(WorkspaceError::Io(format!(
                    "Hub 最多同时附着 {MAX_CDP_GLOBAL} 个浏览器实况流"
                )));
            }
            let per_sess = map.values().filter(|h| h.session_id == session_id).count();
            if per_sess >= MAX_CDP_PER_SESSION {
                return Err(WorkspaceError::Io(format!(
                    "单个会话最多同时附着 {MAX_CDP_PER_SESSION} 个浏览器实况流"
                )));
            }
        }

        let ws_stream = self
            .connect_target_socket(owner_id, &safe_ws, &endpoint)
            .await?;

        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.cdp_tabs.lock().await;
            if let Some(prev) = map.insert(
                tab_id.to_owned(),
                CdpSessionHandle {
                    generation,
                    session_id: session_id.to_owned(),
                    owner_id: owner_id.to_owned(),
                    ctrl_tx,
                },
            ) {
                let _ = prev.ctrl_tx.try_send(CdpControl::Detach);
            }
        }

        let mgr = self.clone();
        let tabs = Arc::clone(&self.cdp_tabs);
        let ephemeral_tx = self.ephemeral_tx.clone();
        let sid = session_id.to_owned();
        let oid = owner_id.to_owned();
        let tid = tab_id.to_owned();

        tokio::spawn(async move {
            let exit = run_cdp_loop(
                ws_stream,
                ctrl_rx,
                ephemeral_tx,
                sid.clone(),
                tid.clone(),
                viewport,
            )
            .await;
            let current = {
                let mut map = tabs.lock().await;
                if map.get(&tid).is_some_and(|h| h.generation == generation) {
                    map.remove(&tid);
                    true
                } else {
                    false
                }
            };
            if current && !matches!(exit, CdpLoopExit::Normal) {
                let detail = match exit {
                    CdpLoopExit::FrameUnavailable => "当前网页未返回画面，请重试连接",
                    _ => "网页实况连接已断开，请重试连接",
                };
                let _ = mgr.ephemeral_tx.send(EventEnvelope {
                    seq: 0,
                    ts: Utc::now().timestamp_millis(),
                    session_id: Some(sid),
                    event: Event::WebPreviewFailed {
                        tab_id: tid,
                        detail: detail.to_owned(),
                    },
                });
                if matches!(exit, CdpLoopExit::FrameUnavailable) {
                    mgr.recover_unhealthy_headless_browser(&oid, port, &target_id)
                        .await;
                }
            }
        });
        Ok(())
    }

    /// 动态调整已附着 CDP 页面的逻辑视口与缩放比（无需重新附着，静态页同步重绘）。
    pub async fn cdp_resize(
        &self,
        tab_id: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        let tx = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| h.ctrl_tx.clone())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        tx.try_send(CdpControl::Resize(viewport))
            .map_err(|_| WorkspaceError::Io("CDP 视口队列繁忙或已断开".into()))
    }

    pub async fn cdp_detach(&self, tab_id: &str) {
        if let Some(handle) = self.cdp_tabs.lock().await.remove(tab_id) {
            let _ = handle.ctrl_tx.try_send(CdpControl::Detach);
        }
    }

    pub async fn cdp_input(
        &self,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        let (tx, owner_id) = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| (h.ctrl_tx.clone(), h.owner_id.clone()))
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        if matches!(
            input,
            WebCdpInputEvent::Click { .. } | WebCdpInputEvent::MouseDown { .. }
        ) {
            self.tab_owners.lock().await.note_interaction(&owner_id);
        }
        tx.try_send(CdpControl::Input(input))
            .map_err(|_| WorkspaceError::Io("CDP 输入队列繁忙或已断开".into()))
    }

    /// 提取已附着 CDP 页面的当前选中文本或全文纯文本（供桌面剪贴板复制与移动端正文阅读）。
    pub async fn cdp_extract_text(
        &self,
        tab_id: &str,
        selection_only: bool,
    ) -> Result<String, WorkspaceError> {
        let tx = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| h.ctrl_tx.clone())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.try_send(CdpControl::ExtractText {
            selection_only,
            reply: reply_tx,
        })
        .map_err(|_| WorkspaceError::Io("CDP 指令队列繁忙或已断开".into()))?;
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| WorkspaceError::Io("提取页面文本超时".into()))?
            .map_err(|_| WorkspaceError::Io("CDP 实况流已断开".into()))?
    }

    pub async fn cdp_navigate(
        &self,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        let action = match action {
            WebCdpNavAction::Goto { url } => WebCdpNavAction::Goto {
                url: validate_cdp_navigate_url(&url)?,
            },
            other => other,
        };
        let tx = {
            let map = self.cdp_tabs.lock().await;
            map.get(tab_id)
                .map(|h| h.ctrl_tx.clone())
                .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?
        };
        tx.try_send(CdpControl::Navigate(action))
            .map_err(|_| WorkspaceError::Io("CDP 导航队列繁忙或已断开".into()))
    }

    pub async fn detach_for_session(&self, session_id: &str) {
        let mut map = self.cdp_tabs.lock().await;
        let ids: Vec<String> = map
            .iter()
            .filter(|(_, v)| v.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            if let Some(handle) = map.remove(&id) {
                let _ = handle.ctrl_tx.try_send(CdpControl::Detach);
            }
        }
    }
}

#[cfg(test)]
#[path = "web_connection_tests.rs"]
mod connection_tests;
