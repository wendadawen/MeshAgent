//! 网页标签后端：Hub 独占托管的单一隔离 Chrome 浏览器实况（Chrome 为唯一真源 + 零标签/空闲自动退出）。
//!
//! 严格安全边界：CDP 调试端口严格限定本机回环；零内置浏览器内核，由 Hub 独占拉起隔离 Chrome for Testing / Chromium，
//! 登录态保存在独立 `browser-profile`，退出时优雅落盘，彻底不囤积跨重启旧标签。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use chrono::Utc;
use mesh_protocol::{Event, EventEnvelope};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{ManagedBrowser, probe_cdp_port};
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_control::SessionTabQuota;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, normalize_loopback_ws_url, parse_cdp_navigate_url, validate_target_id,
};
use crate::workspace::web_stream::{
    CdpControl, CdpLoopCtx, CdpLoopExit, TargetStreamLease, WebFrames, run_cdp_loop_with_ctx,
};

const MAX_CDP_PER_SESSION: usize = 4;
const MAX_CDP_GLOBAL: usize = 16;
/// 最后一个网页关闭后等待几秒再自动退出 Chrome，避免连续切换或新建标签时误退出。
pub(super) const DEFAULT_ZERO_TAB_GRACE_MS: u64 = 5_000;
/// 托管浏览器完全无操作（无推流、无网页操作、无 AI 工具流量）超过 15 分钟自动优雅退出释放内存。
pub(super) const DEFAULT_IDLE_SHUTDOWN_MS: u64 = 15 * 60 * 1000;

type CdpSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[path = "web_lifecycle.rs"]
mod lifecycle;
use lifecycle::BrowserMonitor;

pub(super) fn now_millis() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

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
    owner_id: String,
    session_id: String,
    target_id: String,
    cancel: oneshot::Sender<()>,
}

struct CdpSessionHandle {
    conn_id: uuid::Uuid,
    generation: u64,
    owner_id: String,
    session_id: String,
    target_id: String,
    ctrl_tx: mpsc::Sender<CdpControl>,
    frames: Arc<WebFrames>,
}

impl Drop for CdpSessionHandle {
    fn drop(&mut self) {
        self.frames.detach(self.generation);
    }
}

type TabKey = (uuid::Uuid, String);

fn detach_matching(
    map: &mut HashMap<TabKey, CdpSessionHandle>,
    mut pred: impl FnMut(&CdpSessionHandle) -> bool,
) {
    map.retain(|_, handle| !pred(handle));
}

fn check_cdp_limits(
    map: &HashMap<TabKey, CdpSessionHandle>,
    pending: &HashMap<TabKey, PendingAttach>,
    conn_id: uuid::Uuid,
    session_id: &str,
    tab_id: &str,
) -> Result<(), WorkspaceError> {
    let key = (conn_id, tab_id.to_owned());
    let replacing_active = map.get(&key);
    let replacing_pending = pending.get(&key);
    let total = (map.len() - usize::from(replacing_active.is_some()))
        + (pending.len() - usize::from(replacing_pending.is_some()));
    if total >= MAX_CDP_GLOBAL {
        return Err(WorkspaceError::Io(format!(
            "Hub 最多同时附着 {MAX_CDP_GLOBAL} 个浏览器实况流"
        )));
    }
    let per_sess = map
        .iter()
        .filter(|(k, h)| *k != &key && h.session_id == session_id)
        .count()
        + pending
            .iter()
            .filter(|(k, r)| *k != &key && r.session_id == session_id)
            .count();
    if per_sess >= MAX_CDP_PER_SESSION {
        return Err(WorkspaceError::Io(format!(
            "单个会话最多同时附着 {MAX_CDP_PER_SESSION} 个浏览器实况流"
        )));
    }
    Ok(())
}

/// 宿主机单一托管浏览器与 CDP 实况推流管理器（Chrome 实时页面为唯一真源）。
#[derive(Clone)]
pub struct WebPreviewManager {
    data_dir: PathBuf,
    browser: Arc<Mutex<Option<ManagedBrowser>>>,
    monitor: Arc<Mutex<Option<BrowserMonitor>>>,
    browser_endpoint: Arc<StdMutex<Option<String>>>,
    last_port: Arc<AtomicU16>,
    proxy_port: Arc<AtomicU16>,
    extra_blocked_ports: Arc<StdMutex<Vec<u16>>>,
    cdp_tabs: Arc<Mutex<HashMap<TabKey, CdpSessionHandle>>>,
    pending: Arc<Mutex<HashMap<TabKey, PendingAttach>>>,
    target_streams: Arc<StdMutex<HashMap<String, usize>>>,
    frames: Arc<Mutex<HashMap<uuid::Uuid, Arc<WebFrames>>>>,
    next_gen: Arc<AtomicU64>,
    last_recover_ms: Arc<AtomicU64>,
    last_activity_ms: Arc<AtomicU64>,
    zero_tab_since_ms: Arc<AtomicU64>,
    zero_tab_grace_ms: Arc<AtomicU64>,
    idle_shutdown_ms: Arc<AtomicU64>,
    reaper_wake: Arc<Notify>,
    quota: Arc<StdMutex<SessionTabQuota>>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
}

impl WebPreviewManager {
    pub fn new(data_dir: PathBuf, ephemeral_tx: broadcast::Sender<EventEnvelope>) -> Self {
        Self {
            data_dir,
            browser: Arc::new(Mutex::new(None)),
            monitor: Arc::new(Mutex::new(None)),
            browser_endpoint: Arc::new(StdMutex::new(None)),
            last_port: Arc::new(AtomicU16::new(0)),
            proxy_port: Arc::new(AtomicU16::new(0)),
            extra_blocked_ports: Arc::new(StdMutex::new(Vec::new())),
            cdp_tabs: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::default(),
            target_streams: Arc::default(),
            frames: Arc::default(),
            next_gen: Arc::new(AtomicU64::new(1)),
            last_recover_ms: Arc::new(AtomicU64::new(0)),
            last_activity_ms: Arc::new(AtomicU64::new(now_millis())),
            zero_tab_since_ms: Arc::new(AtomicU64::new(0)),
            zero_tab_grace_ms: Arc::new(AtomicU64::new(DEFAULT_ZERO_TAB_GRACE_MS)),
            idle_shutdown_ms: Arc::new(AtomicU64::new(DEFAULT_IDLE_SHUTDOWN_MS)),
            reaper_wake: Arc::new(Notify::new()),
            quota: Arc::default(),
            ephemeral_tx,
        }
    }

    /// 注册动态绑定的内部回环监听端口（网关、Team MCP、`bg_mcp`），纳入 SSRF 禁访表（V50-946）。
    pub fn add_blocked_loopback_port(&self, port: u16) {
        let mut guard = crate::util::lock_unpoisoned(&self.extra_blocked_ports);
        if port > 0 && !guard.contains(&port) {
            guard.push(port);
        }
    }

    /// 刷新浏览器最近活跃时间，避免用户或 AI 正在操作时被空闲回收。
    pub(super) fn touch_activity(&self) {
        self.last_activity_ms.store(now_millis(), Ordering::Relaxed);
    }

    /// 向全局瞬态通道发送一条 `seq = 0` 控制事件。
    pub(super) fn emit_event(&self, session_id: Option<String>, event: Event) {
        let _ = self.ephemeral_tx.send(EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id,
            event,
        });
    }

    /// 向全部已连接客户端广播托管浏览器标签页变更（`owner_id` 为空表示全局共享浏览器广播）。
    pub(super) fn notify_targets_changed(&self, active_target_id: Option<String>) {
        self.emit_event(
            None,
            Event::WebTargetsChanged {
                owner_id: String::new(),
                active_target_id,
            },
        );
    }

    /// 持有 `self.browser` 锁期间原子清空推流、等待托管浏览器完整退出后再按需摘除监控器，杜绝 `exit 21` 与状态踩踏。
    pub(super) async fn shutdown_browser_locked(
        &self,
        guard: &mut Option<ManagedBrowser>,
        drop_monitor: bool,
    ) -> bool {
        self.clear_all_streams().await;
        let Some(mut b) = guard.take() else {
            if drop_monitor {
                let _ = self.monitor.lock().await.take();
            }
            self.reset_browser_meta();
            return true;
        };
        if !b.shutdown().await {
            *guard = Some(b);
            return false;
        }
        if drop_monitor {
            let _ = self.monitor.lock().await.take();
        }
        self.reset_browser_meta();
        true
    }

    pub(super) async fn has_attached_streams(&self) -> bool {
        !self.cdp_tabs.lock().await.is_empty()
    }

    pub(super) async fn clear_all_streams(&self) {
        let mut tabs = self.cdp_tabs.lock().await;
        tabs.clear();
        self.pending.lock().await.clear();
    }

    /// 页面在 Chrome 中被关闭时立即断开对应实况推流，防止继续推空帧或触发错误弹窗。
    pub(super) async fn detach_target_streams(&self, target_id: &str) {
        let mut tabs = self.cdp_tabs.lock().await;
        self.pending
            .lock()
            .await
            .retain(|_, req| req.target_id != target_id);
        detach_matching(&mut tabs, |h| h.target_id == target_id);
    }

    /// 回收指定会话持有的全部实况推流与待附着请求。
    pub(super) async fn detach_streams_for_session(&self, session_id: &str) {
        let mut tabs = self.cdp_tabs.lock().await;
        self.pending
            .lock()
            .await
            .retain(|_, req| req.session_id != session_id && req.owner_id != session_id);
        detach_matching(&mut tabs, |h| {
            h.session_id == session_id || h.owner_id == session_id
        });
    }

    /// 仅用于测试：自定义零标签宽限与空闲回收阈值，无需真实等待数分钟。
    #[cfg(test)]
    pub(super) fn set_auto_shutdown_delays_for_test(&self, zero_tab_ms: u64, idle_ms: u64) {
        self.zero_tab_grace_ms.store(zero_tab_ms, Ordering::Relaxed);
        self.idle_shutdown_ms.store(idle_ms, Ordering::Relaxed);
        self.reaper_wake.notify_one();
    }

    /// 仅用于真机集成测试：绑定指定隔离 Chrome 实例，避免触碰宿主机日常浏览器。
    #[cfg(test)]
    pub(super) async fn attach_managed_for_test(&self, browser: ManagedBrowser) {
        self.last_port.store(browser.port, Ordering::Relaxed);
        *self.browser.lock().await = Some(browser);
    }

    /// 一键优雅退出托管浏览器（独立任务执行以保取消安全，全程持 `self.browser` 锁完成退出并释放全部资源）。
    pub async fn close_browser(&self) {
        let mgr = self.clone();
        ops::run_cancel_safe_unit(async move {
            let mut guard = mgr.browser.lock().await;
            mgr.shutdown_browser_locked(&mut guard, true).await;
            drop(guard);
            mgr.notify_targets_changed(None);
        })
        .await;
    }

    /// Hub 退出时优雅关闭托管浏览器并清空所有连接帧槽。
    pub async fn shutdown_all(&self) {
        self.close_browser().await;
        self.frames.lock().await.clear();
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

    fn verify_port(&self, port: u16) -> Result<(), WorkspaceError> {
        if self.last_port.load(Ordering::Relaxed) != port {
            return Err(WorkspaceError::BrowserConnection(
                "浏览器实例已变更，请重新连接".into(),
            ));
        }
        Ok(())
    }

    async fn connect_target_socket(
        &self,
        safe_ws: &str,
        endpoint: &Uri,
    ) -> Result<(CdpSocket, u16, String), WorkspaceError> {
        let (port, target_id) = Self::parse_page_target(endpoint)?;
        self.verify_port(port)?;
        let first_error = match connect_cdp_socket(safe_ws).await {
            Ok(socket) => return Ok((socket, port, target_id)),
            Err(err) => err,
        };
        self.verify_port(port)?;
        let live = match self.cdp_targets(port).await {
            Ok(targets) => targets,
            Err(_) => {
                if !self.has_attached_streams().await {
                    self.recover_unhealthy_browser(port, &target_id).await;
                }
                return Err(first_error);
            }
        };
        let Some(target) = live.iter().find(|item| item.id == target_id) else {
            self.notify_targets_changed(None);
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
                if !self.has_attached_streams().await {
                    self.recover_unhealthy_browser(port, &target_id).await;
                }
                Err(err)
            }
        }
    }

    /// 附着指定 CDP 页面并开启按需高清 screencast 推流（键按 `(conn_id, tab_id)` 隔离，禁止跨连接/跨会话抢占）。
    pub async fn cdp_attach(
        &self,
        conn_id: uuid::Uuid,
        owner_id: &str,
        session_id: &str,
        tab_id: &str,
        ws_url: &str,
        viewport: CdpViewport,
    ) -> Result<(), WorkspaceError> {
        self.touch_activity();
        let safe_ws = normalize_loopback_ws_url(ws_url)?;
        let endpoint = safe_ws
            .parse::<Uri>()
            .map_err(|_| WorkspaceError::InvalidPath("浏览器调试地址无效".into()))?;
        let (_, req_target_id) = Self::parse_page_target(&endpoint)?;
        self.verify_target_owner(&req_target_id, owner_id)?;
        let tab_key = (conn_id, tab_id.to_owned());
        let (cancel, mut cancelled) = oneshot::channel();
        // 租约留在当前异步帧栈上：一旦 cdp_attach 在握手期间被取消/报错，Drop 立即释放计数绝不泄漏。
        let lease = TargetStreamLease::acquire(&self.target_streams, &req_target_id);
        let generation = {
            let map = self.cdp_tabs.lock().await;
            let mut pending = self.pending.lock().await;
            pending.retain(|_, req| !req.cancel.is_closed());
            check_cdp_limits(&map, &pending, conn_id, session_id, tab_id)?;
            let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
            pending.insert(
                tab_key.clone(),
                PendingAttach {
                    generation,
                    conn_id,
                    owner_id: owner_id.to_owned(),
                    session_id: session_id.to_owned(),
                    target_id: req_target_id,
                    cancel,
                },
            );
            generation
        };
        let superseded = || WorkspaceError::BrowserConnection("网页附着请求已取消或被接管".into());
        let result = tokio::select! {
            _ = &mut cancelled => return Err(superseded()),
            result = self.connect_target_socket(&safe_ws, &endpoint) => result,
        };
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (frames, ws_stream, port, target_id) = {
            let mut map = self.cdp_tabs.lock().await;
            let mut pending = self.pending.lock().await;
            if !pending
                .get(&tab_key)
                .is_some_and(|req| req.generation == generation)
            {
                return Err(superseded());
            }
            let Some(_pending_req) = pending.remove(&tab_key) else {
                return Err(superseded());
            };
            let (ws_stream, port, target_id) = result?;
            self.verify_port(port)?;
            self.verify_target_owner(&target_id, owner_id)?;
            check_cdp_limits(&map, &pending, conn_id, session_id, tab_id)?;
            let frames = self.web_frames(conn_id).await;
            frames.attach(generation, tab_id);
            map.insert(
                tab_key.clone(),
                CdpSessionHandle {
                    conn_id,
                    generation,
                    owner_id: owner_id.to_owned(),
                    session_id: session_id.to_owned(),
                    target_id: target_id.clone(),
                    ctrl_tx,
                    frames: frames.clone(),
                },
            );
            (frames, ws_stream, port, target_id)
        };
        crate::util::lock_unpoisoned(&self.quota).touch_tab(&target_id, now_millis());

        let mgr = self.clone();
        let tabs = Arc::clone(&self.cdp_tabs);
        let sid = session_id.to_owned();
        let tid = tab_id.to_owned();
        let drop_key = tab_key;

        tokio::spawn(async move {
            let sid_for_err = sid.clone();
            let tid_for_err = tid.clone();
            let frames_for_loop = frames.clone();
            let loop_res = tokio::spawn(run_cdp_loop_with_ctx(
                ws_stream,
                ctrl_rx,
                frames_for_loop,
                CdpLoopCtx {
                    generation,
                    session_id: sid_for_err,
                    tab_id: tid_for_err,
                    viewport,
                    interactive: true,
                    target_stream_lease: Some(lease),
                },
            ))
            .await;
            let exit = match loop_res {
                Ok(exit) => exit,
                Err(join_err) => {
                    tracing::error!(tab_id = %tid, "CDP 实况推流任务异常中止: {join_err}");
                    CdpLoopExit::Disconnected
                }
            };
            {
                let mut map = tabs.lock().await;
                if !map
                    .get(&drop_key)
                    .is_some_and(|h| h.generation == generation)
                {
                    return;
                }
                map.remove(&drop_key);
                if matches!(exit, CdpLoopExit::Normal)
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
                mgr.recover_unhealthy_browser(port, &target_id).await;
            }
        });
        Ok(())
    }

    fn lookup_attached_tab<'a>(
        map: &'a HashMap<TabKey, CdpSessionHandle>,
        conn_id: uuid::Uuid,
        tab_id: &str,
        expected_session_id: Option<&str>,
    ) -> Result<&'a CdpSessionHandle, WorkspaceError> {
        let handle = map
            .get(&(conn_id, tab_id.to_owned()))
            .ok_or_else(|| WorkspaceError::InvalidPath(format!("CDP 标签未附着: {tab_id}")))?;
        if let Some(session_id) = expected_session_id
            && handle.session_id != session_id
        {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：无权操作其他会话或连接的浏览器标签".into(),
            ));
        }
        Ok(handle)
    }

    /// 预检 `(conn_id, tab_id)` 是否已附着且归属 `session_id`（避免路径探测 oracle）。
    pub async fn verify_attached_tab(
        &self,
        conn_id: uuid::Uuid,
        tab_id: &str,
        session_id: &str,
    ) -> Result<(), WorkspaceError> {
        let map = self.cdp_tabs.lock().await;
        Self::lookup_attached_tab(&map, conn_id, tab_id, Some(session_id))?;
        Ok(())
    }

    /// 向已附着且归属当前连接的 CDP 标签页投递控制指令（导航 URL 在此统一校验）。
    pub async fn cdp_control(
        &self,
        conn_id: uuid::Uuid,
        tab_id: &str,
        expected_session_id: Option<&str>,
        mut control: CdpControl,
    ) -> Result<(), WorkspaceError> {
        if let CdpControl::Navigate(mesh_protocol::WebCdpNavAction::Goto { ref mut url }) = control
        {
            *url = parse_cdp_navigate_url(url, &self.blocked_loopback_ports())?;
        }
        self.touch_activity();
        let target_id = {
            let map = self.cdp_tabs.lock().await;
            let handle = Self::lookup_attached_tab(&map, conn_id, tab_id, expected_session_id)?;
            let touch_lru = matches!(control, CdpControl::Navigate(_));
            handle
                .ctrl_tx
                .try_send(control)
                .map_err(|_| WorkspaceError::Io("CDP 指令队列繁忙或已断开".into()))?;
            touch_lru.then(|| handle.target_id.clone())
        };
        if let Some(tid) = target_id {
            crate::util::lock_unpoisoned(&self.quota).touch_tab(&tid, now_millis());
        }
        Ok(())
    }

    pub(crate) async fn web_frames(&self, conn_id: uuid::Uuid) -> Arc<WebFrames> {
        self.frames.lock().await.entry(conn_id).or_default().clone()
    }
}

#[path = "web_ops.rs"]
mod ops;

#[cfg(test)]
#[path = "web_resilience_tests.rs"]
mod resilience_tests;
