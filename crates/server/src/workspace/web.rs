//! 网页标签后端：Hub 独占托管的隔离 Chrome 浏览器实况（按需拉起 + 多标签页 + CDP screencast 无锁共控）。
//!
//! 严格安全边界：CDP 调试端口严格限定本机回环；零内置浏览器内核，由 Hub 独占拉起隔离 Chrome for Testing / Chromium 并按根会话隔离。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use chrono::Utc;
use mesh_protocol::{Event, EventEnvelope, WebCdpInputEvent, WebCdpNavAction};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{ManagedBrowser, probe_cdp_port};
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, normalize_loopback_ws_url, validate_cdp_navigate_url, validate_target_id,
};
pub(crate) use crate::workspace::web_stream::WebFrames;
use crate::workspace::web_stream::{CdpControl, CdpLoopExit, CdpNav, run_cdp_loop};
use crate::workspace::web_tabs::TabOwnership;

const MAX_CDP_PER_SESSION: usize = 4;
const MAX_CDP_GLOBAL: usize = 16;
type CdpSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[path = "web_lifecycle.rs"]
mod lifecycle;
use lifecycle::BrowserMonitor;
#[path = "web_cleanup.rs"]
mod cleanup;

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

struct PendingAttach {
    generation: u64,
    conn_id: uuid::Uuid,
    owner: String,
    cancel: oneshot::Sender<()>,
}

struct CdpSessionHandle {
    conn_id: uuid::Uuid,
    generation: u64,
    session_id: String,
    owner_id: String,
    ctrl_tx: mpsc::Sender<CdpControl>,
    frames: Arc<WebFrames>,
}

impl Drop for CdpSessionHandle {
    fn drop(&mut self) {
        self.frames.detach(self.generation);
    }
}

fn detach_matching(
    map: &mut HashMap<String, CdpSessionHandle>,
    mut pred: impl FnMut(&CdpSessionHandle) -> bool,
) {
    map.retain(|_, handle| !pred(handle));
}

fn check_cdp_limits(
    map: &HashMap<String, CdpSessionHandle>,
    session_id: &str,
    tab_id: &str,
) -> Result<(), WorkspaceError> {
    let replacing = map.get(tab_id);
    let total = map.len() - usize::from(replacing.is_some());
    if total >= MAX_CDP_GLOBAL {
        return Err(WorkspaceError::Io(format!(
            "Hub 最多同时附着 {MAX_CDP_GLOBAL} 个浏览器实况流"
        )));
    }
    let replacing_same_session = replacing.is_some_and(|h| h.session_id == session_id);
    let per_sess = map.values().filter(|h| h.session_id == session_id).count()
        - usize::from(replacing_same_session);
    if per_sess >= MAX_CDP_PER_SESSION {
        return Err(WorkspaceError::Io(format!(
            "单个会话最多同时附着 {MAX_CDP_PER_SESSION} 个浏览器实况流"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProxyTargetDecision {
    OwnedPage { claimed: bool },
    UnownedPage,
    NonPage,
    Reject,
}

/// 宿主机浏览器与 CDP 实况推流管理器。
#[derive(Clone)]
pub struct WebPreviewManager {
    data_dir: PathBuf,
    browser: Arc<Mutex<Option<ManagedBrowser>>>,
    monitor: Arc<Mutex<Option<BrowserMonitor>>>,
    last_port: Arc<AtomicU16>,
    cdp_tabs: Arc<Mutex<HashMap<String, CdpSessionHandle>>>,
    pending: Arc<Mutex<HashMap<String, PendingAttach>>>,
    frames: Arc<Mutex<HashMap<uuid::Uuid, Arc<WebFrames>>>>,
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
            monitor: Arc::new(Mutex::new(None)),
            browser: Arc::new(Mutex::new(None)),
            last_port: Arc::new(AtomicU16::new(0)),
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::default(),
            frames: Arc::default(),
            tab_owners: Arc::new(Mutex::new(owners)),
            next_gen: Arc::new(AtomicU64::new(1)),
            last_recover_ms: Arc::new(AtomicU64::new(0)),
            ephemeral_tx,
        }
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

    pub(super) async fn proxy_owner_of(&self, target_id: &str) -> Option<String> {
        self.tab_owners
            .lock()
            .await
            .owner_of(target_id)
            .map(str::to_owned)
    }

    #[cfg(test)]
    pub(super) async fn proxy_register_target(&self, target_id: &str, owner_id: &str) -> bool {
        self.tab_owners
            .lock()
            .await
            .register_if_unowned(target_id, owner_id, None)
    }

    pub(super) async fn proxy_remove_target(&self, target_id: &str, owner_id: &str) -> bool {
        let mut owners = self.tab_owners.lock().await;
        owners.owner_of(target_id) == Some(owner_id) && owners.remove(target_id).is_some()
    }

    pub(super) async fn proxy_classify_target(
        &self,
        owner_id: &str,
        ttype: &str,
        tid: &str,
        opener: Option<&str>,
        opener_frame: Option<&str>,
        url: Option<&str>,
    ) -> ProxyTargetDecision {
        let mut owners = self.tab_owners.lock().await;
        if ttype.is_empty() || ttype == "page" {
            let (owned, claimed) =
                owners.claim_proxy_page(tid, opener, opener_frame, owner_id, url);
            if owned {
                return ProxyTargetDecision::OwnedPage { claimed };
            }
            let unowned = !tid.is_empty()
                && opener.is_none_or(str::is_empty)
                && opener_frame.is_none_or(str::is_empty)
                && owners.owner_of(tid).is_none();
            return if unowned {
                ProxyTargetDecision::UnownedPage
            } else {
                ProxyTargetDecision::Reject
            };
        }
        let mut matched_owner = false;
        for id in [Some(tid), opener, opener_frame].into_iter().flatten() {
            if !id.is_empty()
                && let Some(o) = owners.owner_of(id)
            {
                if o != owner_id {
                    return ProxyTargetDecision::Reject;
                }
                matched_owner = true;
            }
        }
        // 非页面目标（worker / OOP iframe）仅在明确归属本会话或属于 browser 根节点时放行，避免跨会话泄露。
        if matched_owner || ttype == "browser" {
            ProxyTargetDecision::NonPage
        } else {
            ProxyTargetDecision::Reject
        }
    }

    /// 仅用于真机集成测试：绑定指定隔离 Chrome 端口，避免触碰宿主机正在使用的 9222 浏览器。
    #[cfg(test)]
    pub(super) async fn attach_managed_for_test(&self, browser: ManagedBrowser) {
        self.last_port.store(browser.port, Ordering::Relaxed);
        *self.browser.lock().await = Some(browser);
    }

    /// Hub 退出时优雅关闭由 MeshAgent 托管拉起的浏览器子进程。
    pub async fn shutdown_all(&self) {
        let mut tabs = self.cdp_tabs.lock().await;
        tabs.clear();
        self.pending.lock().await.clear();
        drop(tabs);
        self.frames.lock().await.clear();
        if let Some(mut b) = self.browser.lock().await.take() {
            b.shutdown().await;
        }
        self.monitor.lock().await.take();
    }

    fn parse_page_target(endpoint: &Uri) -> Result<(u16, String), WorkspaceError> {
        let port = endpoint
            .port_u16()
            .filter(|&port| port > 0)
            .ok_or_else(|| WorkspaceError::InvalidPath("浏览器调试端口无效".into()))?;
        if endpoint.query().is_some() {
            return Err(WorkspaceError::InvalidPath("浏览器调试地址无效".into()));
        }
        let raw_target_id = endpoint
            .path()
            .strip_prefix("/devtools/page/")
            .ok_or_else(|| WorkspaceError::InvalidPath("仅允许附着浏览器页面调试地址".into()))?;
        let target_id = validate_target_id(raw_target_id)?.to_owned();
        Ok((port, target_id))
    }

    fn verify_attach_owner_locked(
        &self,
        owners: &TabOwnership,
        owner_id: &str,
        port: u16,
        target_id: &str,
    ) -> Result<(), WorkspaceError> {
        if owner_id.trim().is_empty() {
            return Err(WorkspaceError::InvalidPath("缺少网页标签归属会话".into()));
        }
        if self.last_port.load(Ordering::Relaxed) != port {
            return Err(WorkspaceError::BrowserConnection(
                "浏览器实例已变更，请重新连接".into(),
            ));
        }
        if owners.owner_of(target_id) != Some(owner_id) {
            return Err(WorkspaceError::InvalidPath(
                "该网页标签不属于当前会话，无法接管".into(),
            ));
        }
        Ok(())
    }

    async fn verify_attach_owner(
        &self,
        owner_id: &str,
        port: u16,
        target_id: &str,
    ) -> Result<(), WorkspaceError> {
        let owners = self.tab_owners.lock().await;
        self.verify_attach_owner_locked(&owners, owner_id, port, target_id)
    }

    async fn recover_failed_attach(&self, owner_id: &str, port: u16, target_id: &str) {
        // 替换握手失败不重启仍在推流的浏览器；存量流若确实断开，会自行触发恢复。
        if !self
            .cdp_tabs
            .lock()
            .await
            .values()
            .any(|h| h.owner_id == owner_id)
        {
            self.recover_unhealthy_browser(owner_id, port, target_id)
                .await;
        }
    }

    async fn connect_target_socket(
        &self,
        owner_id: &str,
        safe_ws: &str,
        endpoint: &Uri,
    ) -> Result<(CdpSocket, u16, String), WorkspaceError> {
        let (port, target_id) = Self::parse_page_target(endpoint)?;
        self.verify_attach_owner(owner_id, port, &target_id).await?;
        let first_error = match connect_cdp_socket(safe_ws).await {
            Ok(socket) => return Ok((socket, port, target_id)),
            Err(err) => err,
        };
        // 归档或手动关闭可能已在首连失败期间移除归属，避免继续拉取清单、广播变更或触发恢复。
        self.verify_attach_owner(owner_id, port, &target_id).await?;
        // Chrome 的页面调试连接可能在载入或恢复时暂时拒绝，先从当前会话的真实页面清单重新确认目标。
        let live = match self.cdp_targets(port, owner_id).await {
            Ok(targets) => targets,
            Err(_) => {
                self.recover_failed_attach(owner_id, port, &target_id).await;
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
        let current_endpoint = current_ws
            .parse::<Uri>()
            .map_err(|_| WorkspaceError::InvalidPath("浏览器调试地址无效".into()))?;
        let (current_port, current_target_id) = Self::parse_page_target(&current_endpoint)?;
        if current_port != port || current_target_id != target_id {
            return Err(first_error);
        }
        match connect_cdp_socket(&current_ws).await {
            Ok(socket) => Ok((socket, port, target_id)),
            Err(err) => {
                self.recover_failed_attach(owner_id, port, &target_id).await;
                Err(err)
            }
        }
    }

    /// 附着指定 CDP 页面并开启按需高清 screencast 推流（自动按客户端视口重排并带代际防竞争清理）。
    pub async fn cdp_attach(
        &self,
        conn_id: uuid::Uuid,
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
        let (cancel, mut cancelled) = oneshot::channel();
        // 锁序统一为归属、实况、在途请求；网络握手期间不持锁、不拆原流。
        let generation = {
            let map = self.cdp_tabs.lock().await;
            let mut pending = self.pending.lock().await;
            pending.retain(|_, req| !req.cancel.is_closed());
            if map.get(tab_id).is_some_and(|h| h.owner_id != owner_id)
                || pending.get(tab_id).is_some_and(|req| req.owner != owner_id)
            {
                return Err(WorkspaceError::InvalidPath(
                    "该网页标签不属于当前会话，无法接管".into(),
                ));
            }
            check_cdp_limits(&map, session_id, tab_id)?;
            let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
            pending.insert(
                tab_id.to_owned(),
                PendingAttach {
                    generation,
                    conn_id,
                    owner: owner_id.to_owned(),
                    cancel,
                },
            );
            generation
        };
        let superseded = || WorkspaceError::BrowserConnection("网页附着请求已取消或被接管".into());
        let result = tokio::select! {
            _ = &mut cancelled => return Err(superseded()),
            result = self.connect_target_socket(owner_id, &safe_ws, &endpoint) => result,
        };
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (frames, ws_stream, port, target_id) = {
            let owners = self.tab_owners.lock().await;
            let mut map = self.cdp_tabs.lock().await;
            let mut pending = self.pending.lock().await;
            if !pending
                .get(tab_id)
                .is_some_and(|req| req.generation == generation)
            {
                return Err(superseded());
            }
            pending.remove(tab_id);
            let (ws_stream, port, target_id) = result?;
            self.verify_attach_owner_locked(&owners, owner_id, port, &target_id)?;
            check_cdp_limits(&map, session_id, tab_id)?;
            let frames = self.web_frames(conn_id).await;
            frames.attach(generation, tab_id);
            map.insert(
                tab_id.to_owned(),
                CdpSessionHandle {
                    conn_id,
                    generation,
                    session_id: session_id.to_owned(),
                    owner_id: owner_id.to_owned(),
                    ctrl_tx,
                    frames: frames.clone(),
                },
            );
            (frames, ws_stream, port, target_id)
        };

        let mgr = self.clone();
        let tabs = Arc::clone(&self.cdp_tabs);
        let sid = session_id.to_owned();
        let oid = owner_id.to_owned();
        let tid = tab_id.to_owned();

        tokio::spawn(async move {
            let exit = run_cdp_loop(
                ws_stream,
                ctrl_rx,
                frames.clone(),
                generation,
                sid.clone(),
                tid.clone(),
                viewport,
            )
            .await;
            {
                let owners = mgr.tab_owners.lock().await;
                let mut map = tabs.lock().await;
                if !map.get(&tid).is_some_and(|h| h.generation == generation) {
                    return;
                }
                map.remove(&tid);
                if matches!(exit, CdpLoopExit::Normal)
                    || owners.owner_of(&target_id) != Some(oid.as_str())
                    || mgr.last_port.load(Ordering::Relaxed) != port
                {
                    return;
                }
                let detail = match exit {
                    CdpLoopExit::FrameUnavailable => "当前网页未返回画面，请重试连接",
                    _ => "网页实况连接已断开，请重试连接",
                };
                let failure = EventEnvelope {
                    seq: 0,
                    ts: Utc::now().timestamp_millis(),
                    session_id: Some(sid),
                    event: Event::WebPreviewFailed {
                        tab_id: tid.clone(),
                        detail: detail.to_owned(),
                    },
                };
                frames.remember_failure(tid, failure.clone());
                let _ = mgr.ephemeral_tx.send(failure);
            }
            if matches!(exit, CdpLoopExit::FrameUnavailable) || !probe_cdp_port(port).await {
                mgr.recover_unhealthy_browser(&oid, port, &target_id).await;
            }
        });
        Ok(())
    }

    // 发送端由句柄独占，删除句柄即可关闭通道，队列已满时也无需排队发送 Detach。
    async fn cdp_ctrl(&self, tab_id: &str, control: CdpControl) -> Result<(), WorkspaceError> {
        let map = self.cdp_tabs.lock().await;
        let handle = map
            .get(tab_id)
            .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?;
        handle
            .ctrl_tx
            .try_send(control)
            .map_err(|_| WorkspaceError::Io("CDP 指令队列繁忙或已断开".into()))
    }

    /// 动态调整已附着 CDP 页面的逻辑视口与缩放比（无需重新附着，静态页同步重绘）。
    pub async fn cdp_resize(
        &self,
        tab_id: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(tab_id, CdpControl::Resize(viewport)).await
    }

    pub(crate) async fn web_frames(&self, conn_id: uuid::Uuid) -> Arc<WebFrames> {
        self.frames.lock().await.entry(conn_id).or_default().clone()
    }

    /// 只回收本连接仍持有的实况流，不影响页面及其他连接接管的新一代流。
    pub async fn detach_for_conn(&self, conn_id: uuid::Uuid) {
        let mut map = self.cdp_tabs.lock().await;
        self.pending
            .lock()
            .await
            .retain(|_, req| req.conn_id != conn_id);
        detach_matching(&mut map, |handle| handle.conn_id == conn_id);
        self.frames.lock().await.remove(&conn_id);
    }

    pub async fn cdp_detach_for_conn(&self, conn_id: uuid::Uuid, tab_id: &str) {
        let mut map = self.cdp_tabs.lock().await;
        let mut pending = self.pending.lock().await;
        if pending
            .get(tab_id)
            .is_some_and(|req| req.conn_id == conn_id)
        {
            pending.remove(tab_id);
        }
        if map.get(tab_id).is_some_and(|h| h.conn_id == conn_id) {
            map.remove(tab_id);
        }
    }

    #[cfg(test)]
    pub(super) async fn cdp_detach(&self, tab_id: &str) {
        self.cdp_detach_for_conn(uuid::Uuid::nil(), tab_id).await;
    }

    pub async fn cdp_input(
        &self,
        tab_id: &str,
        input: WebCdpInputEvent,
    ) -> Result<(), WorkspaceError> {
        self.cdp_ctrl(tab_id, CdpControl::Input(input)).await
    }

    /// 提取已附着 CDP 页面的当前选中文本（供快捷键复制与剪切）。
    pub async fn cdp_extract_selection(&self, tab_id: &str) -> Result<String, WorkspaceError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cdp_ctrl(tab_id, CdpControl::ExtractSelection { reply: reply_tx })
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| WorkspaceError::Io("提取页面选中文本超时".into()))?
            .map_err(|_| WorkspaceError::Io("CDP 实况流已断开".into()))?
    }

    pub async fn cdp_navigate(
        &self,
        tab_id: &str,
        action: WebCdpNavAction,
    ) -> Result<(), WorkspaceError> {
        let nav = match action {
            WebCdpNavAction::Goto { url } => CdpNav::Goto(validate_cdp_navigate_url(&url)?),
            WebCdpNavAction::Reload => CdpNav::Reload,
            WebCdpNavAction::Back => CdpNav::Back,
            WebCdpNavAction::Forward => CdpNav::Forward,
        };
        self.cdp_ctrl(tab_id, CdpControl::Navigate(nav)).await
    }
}

#[cfg(test)]
#[path = "web_connection_tests.rs"]
mod connection_tests;

#[cfg(test)]
#[path = "web_resilience_tests.rs"]
mod resilience_tests;
