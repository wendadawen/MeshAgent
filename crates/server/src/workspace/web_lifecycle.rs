//! Hub 托管隔离浏览器的实例生命周期、故障自愈恢复与弹窗归属监听。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use futures_util::StreamExt;
use mesh_protocol::{CdpTargetInfo, Event, EventEnvelope, WebBrowserInfo, WebCdpNavAction};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Message, http::Uri};

use super::{CdpSocket, WebPreviewManager, connect_cdp_socket};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    ManagedBrowser, cdp_close_tab, cdp_create_tab, launch_managed_browser, probe_cdp_port,
};
use crate::workspace::web_cdp::parse_cdp_target;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, cdp_http_get, normalize_loopback_ws_url, validate_target_id,
};
use crate::workspace::web_tabs::TabOwnership;
use crate::workspace::web_window::{cdp_call_buffered, cdp_call_once, focus_page_in_window};

const RECOVER_COOLDOWN_MS: u64 = 15_000;
const RENDER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct BrowserMonitor {
    endpoint: String,
    task: JoinHandle<()>,
}

impl Drop for BrowserMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn require_owner_id(owner_id: &str) -> Result<&str, WorkspaceError> {
    let trimmed = owner_id.trim();
    if trimmed.is_empty() {
        return Err(WorkspaceError::InvalidPath("缺少网页标签归属会话".into()));
    }
    Ok(trimmed)
}

impl WebPreviewManager {
    /// 按需启动或复用 Hub 独占托管的隔离浏览器，并返回当前会话已拥有的标签清单（为 0 时直接返回空列表，不自动打开空白页）。
    pub async fn ensure_browser(&self, owner_id: &str) -> Result<WebBrowserInfo, WorkspaceError> {
        let owner_id = require_owner_id(owner_id)?;
        let mut guard = self.browser.lock().await;
        let (port, headed) = if let Some(browser) = guard.as_mut()
            && browser.is_running()
        {
            let port = browser.port;
            let headed = browser.headed;
            if !probe_cdp_port(port).await {
                drop(guard);
                self.recover_unhealthy_browser(owner_id, port, "").await;
                return Err(WorkspaceError::BrowserConnection(
                    "浏览器正在恢复，请重试连接".into(),
                ));
            }
            (port, headed)
        } else {
            guard.take();
            let launched = launch_managed_browser(&self.data_dir).await?;
            let port = launched.port;
            let headed = launched.headed;
            *guard = Some(launched);
            (port, headed)
        };
        let targets = self.activate_browser(port, owner_id).await?;
        Ok(WebBrowserInfo {
            port,
            targets,
            headed,
        })
    }

    /// 由持有浏览器锁的调用方执行，保证并发连接与自动恢复只创建一次旧标签。
    pub(super) async fn activate_browser(
        &self,
        port: u16,
        owner_id: &str,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let endpoint = self.browser_endpoint(port).await?;
        let live = self.raw_cdp_targets(port).await?;
        let pending = {
            let mut owners = self.tab_owners.lock().await;
            owners.select_browser(&endpoint, &live);
            owners
                .pending_restore_for(owner_id)
                .into_iter()
                .map(|(id, tab)| {
                    let generation = owners.generation(&tab.owner_id);
                    (id, tab, generation)
                })
                .collect::<Vec<_>>()
        };
        self.last_port.store(port, Ordering::Relaxed);
        if let Err(err) = self.ensure_monitor(&endpoint).await {
            tracing::warn!(port, "监听 Chrome 标签事件失败: {err}");
        }

        self.retry_closing(None).await;
        let mut restored_owners = HashMap::new();
        for (old_id, tab, generation) in pending {
            if self.owner_generation(&tab.owner_id).await != generation {
                continue;
            }
            match open_target(port, tab.url.as_deref()).await {
                Ok(target) => {
                    let mut owners = self.tab_owners.lock().await;
                    let owner = (owners.generation(&tab.owner_id) == generation)
                        .then(|| owners.restore_tab(&old_id, &target))
                        .flatten();
                    if let Some(owner) = owner {
                        restored_owners
                            .entry(owner)
                            .or_insert_with(|| target.id.clone());
                    } else {
                        owners.queue_close(&target.id, &tab.owner_id);
                        drop(owners);
                        self.retry_closing(Some(&tab.owner_id)).await;
                    }
                }
                Err(err) => tracing::warn!(owner_id = %tab.owner_id, "恢复网页标签失败: {err}"),
            }
        }
        for (owner, active) in restored_owners {
            if self.tab_owners.lock().await.owner_of(&active) == Some(owner.as_str()) {
                self.notify_targets_changed(&owner, Some(active));
            }
        }

        let observed = self.tab_owners.lock().await.known_ids();
        let live = self.raw_cdp_targets(port).await?;
        Ok(self
            .tab_owners
            .lock()
            .await
            .sync_and_filter(&live, owner_id, &observed))
    }

    pub async fn cdp_new_tab(
        &self,
        port: u16,
        url: Option<&str>,
        owner_id: &str,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let owner_id = require_owner_id(owner_id)?;
        let generation = self.owner_generation(owner_id).await;
        let archived = || WorkspaceError::InvalidPath("网页归属会话已归档".into());
        let _guard = self.browser.lock().await;
        if self.owner_generation(owner_id).await != generation {
            return Err(archived());
        }
        self.check_instance(port).await?;
        if url.is_none() {
            let live = self.raw_cdp_targets(port).await?;
            let mut owners = self.tab_owners.lock().await;
            if owners.generation(owner_id) != generation {
                return Err(archived());
            }
            if let Some(claimed) = owners.claim_unowned_blank(&live, owner_id) {
                self.notify_targets_changed(owner_id, Some(claimed.id.clone()));
                return Ok(claimed);
            }
        }
        let target = open_target(port, url).await?;
        let mut owners = self.tab_owners.lock().await;
        if owners.generation(owner_id) != generation {
            owners.queue_close(&target.id, owner_id);
            drop(owners);
            self.retry_closing(Some(owner_id)).await;
            return Err(archived());
        }
        if !owners.register_if_unowned(&target.id, owner_id, Some(&target.url)) {
            return Err(WorkspaceError::InvalidPath("新页面归属已变更".into()));
        }
        self.notify_targets_changed(owner_id, Some(target.id.clone()));
        Ok(target)
    }

    pub async fn cdp_close_tab(&self, port: u16, target_id: &str) -> Result<(), WorkspaceError> {
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        cdp_close_tab(port, target_id).await?;
        if let Some(owner) = self.tab_owners.lock().await.remove(target_id) {
            self.notify_targets_changed(&owner, None);
        }
        Ok(())
    }

    /// 在宿主机真实 Chrome 窗口中聚焦归属当前会话的标签页，可选顺带执行导航动作。
    pub async fn focus_browser_tab(
        &self,
        port: u16,
        target_id: &str,
        owner_id: &str,
        action: Option<WebCdpNavAction>,
    ) -> Result<(), WorkspaceError> {
        let owner_id = require_owner_id(owner_id)?;
        let safe_id = validate_target_id(target_id)?;
        let (page_ws, browser_ws, chrome_pid) = {
            let guard = self.browser.lock().await;
            self.check_instance(port).await?;
            if self.tab_owners.lock().await.owner_of(safe_id) != Some(owner_id) {
                return Err(WorkspaceError::InvalidPath(
                    "该网页标签不属于当前会话，无法操作".into(),
                ));
            }
            let live = self.raw_cdp_targets(port).await?;
            let target = live
                .into_iter()
                .find(|t| t.id == safe_id)
                .ok_or_else(|| WorkspaceError::BrowserConnection("网页标签已关闭".into()))?;
            let bws = self.browser_endpoint(port).await.ok();
            let pid = guard
                .as_ref()
                .filter(|b| b.headed)
                .and_then(ManagedBrowser::pid);
            (target.ws_url, bws, pid)
        };
        let navigated = action.is_some();
        focus_page_in_window(browser_ws.as_deref(), safe_id, &page_ws, action, chrome_pid).await?;
        if navigated {
            self.notify_targets_changed(owner_id, Some(safe_id.to_owned()));
        }
        Ok(())
    }

    pub async fn cdp_targets(
        &self,
        port: u16,
        owner_id: &str,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let owner_id = require_owner_id(owner_id)?;
        let _guard = self.browser.lock().await;
        let observed = self.tab_owners.lock().await.known_ids();
        let live = self.raw_cdp_targets(port).await?;
        let endpoint = self.browser_endpoint(port).await?;
        let mut owners = self.tab_owners.lock().await;
        // 清单读取后验证实例，避免用恰好重启的 Chrome 清单删除待恢复标签。
        if self.last_port.load(Ordering::Relaxed) != port || !owners.is_browser(&endpoint) {
            return Err(WorkspaceError::BrowserConnection(
                "浏览器实例已变更，请重新连接".into(),
            ));
        }
        Ok(owners.sync_and_filter(&live, owner_id, &observed))
    }

    async fn check_instance(&self, port: u16) -> Result<(), WorkspaceError> {
        if self.last_port.load(Ordering::Relaxed) == port {
            let endpoint = self.browser_endpoint(port).await?;
            if self.tab_owners.lock().await.is_browser(&endpoint) {
                return Ok(());
            }
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器实例已变更，请重新连接".into(),
        ))
    }

    async fn browser_endpoint(&self, port: u16) -> Result<String, WorkspaceError> {
        let version = self.browser_version_json(port).await?;
        let raw = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| WorkspaceError::BrowserConnection("浏览器未返回调试实例地址".into()))?;
        let endpoint = normalize_loopback_ws_url(raw)?;
        if endpoint.parse::<Uri>().is_ok_and(|uri| {
            uri.port_u16() == Some(port) && uri.path().starts_with("/devtools/browser/")
        }) {
            return Ok(endpoint);
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器调试实例地址无效".into(),
        ))
    }

    pub(in crate::workspace) async fn browser_version_json(
        &self,
        port: u16,
    ) -> Result<Value, WorkspaceError> {
        let (status, bytes) = cdp_http_get(port, "/json/version").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP /json/version 返回状态码 {status}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 版本信息失败: {err}")))
    }

    pub(super) async fn raw_cdp_targets(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        if port == 0 {
            return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
        }
        let (status, bytes) = cdp_http_get(port, "/json/list").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP 端口 {port} 返回状态码 {status}"
            )));
        }
        let list: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
        Ok(list.iter().filter_map(parse_cdp_target).collect())
    }

    /// 先判定单页故障，确认 Hub 托管浏览器失去整体渲染能力后才重启托管子进程并恢复标签。
    pub(super) async fn recover_unhealthy_browser(
        &self,
        owner_id: &str,
        port: u16,
        failed_target: &str,
    ) {
        // 浏览器锁串行化恢复与归档。确认仍是同一实例、同一归属后才占用冷却窗口。
        let mut guard = self.browser.lock().await;
        if self.last_port.load(Ordering::Relaxed) != port
            || guard.as_ref().is_some_and(|browser| browser.port != port)
            || (!failed_target.is_empty()
                && self.tab_owners.lock().await.owner_of(failed_target) != Some(owner_id))
        {
            return;
        }
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        if now_ms.saturating_sub(self.last_recover_ms.load(Ordering::Relaxed)) < RECOVER_COOLDOWN_MS
        {
            return;
        }
        self.last_recover_ms.store(now_ms, Ordering::Relaxed);

        if let Ok(targets) = self.raw_cdp_targets(port).await {
            // 先保存已提交的地址。关闭整个实例时 Chrome 会逐个销毁 target。
            for target in &targets {
                self.tab_owners
                    .lock()
                    .await
                    .update_url(&target.id, &target.url);
            }
            // 卡住的空白标签可以原地恢复，不破坏其它会话的页面与登录态。
            if let Some(target) = targets
                .iter()
                .find(|t| t.id == failed_target && t.url == "about:blank")
                && self.tab_owners.lock().await.owner_of(&target.id) == Some(owner_id)
                && page_renders(&target.ws_url, true).await
            {
                self.notify_targets_changed(owner_id, Some(target.id.clone()));
                return;
            }
            for target in targets.iter().filter(|t| t.id != failed_target).take(3) {
                if page_renders(&target.ws_url, false).await {
                    tracing::warn!(port, "其它页面渲染正常，保留托管浏览器");
                    return;
                }
            }
        }
        if guard.is_none() {
            return;
        }
        // 原页面可能全部在加载或已失效；仅在确有托管浏览器实例时使用独立空白页二次确认渲染能力。
        if let Ok(item) = cdp_create_tab(port, None).await
            && let Some(probe) = parse_cdp_target(&item)
        {
            let healthy = page_renders(&probe.ws_url, false).await;
            let _ = cdp_close_tab(port, &probe.id).await;
            if healthy {
                return;
            }
        }

        let Some(mut managed) = guard.take() else {
            return;
        };
        if !managed.shutdown().await {
            *guard = Some(managed);
            return;
        }
        tracing::warn!(port, "已确认托管浏览器渲染故障并正常退出，正在恢复");
        let launched = match launch_managed_browser(&self.data_dir).await {
            Ok(launched) => launched,
            Err(err) => {
                tracing::error!("托管浏览器恢复失败: {err}");
                return;
            }
        };
        let next_port = launched.port;
        *guard = Some(launched);
        match self.activate_browser(next_port, owner_id).await {
            Ok(targets) => {
                if !owner_id.is_empty() {
                    self.notify_targets_changed(
                        owner_id,
                        targets.first().map(|target| target.id.clone()),
                    );
                }
            }
            Err(err) => tracing::error!("恢复托管浏览器标签失败: {err}"),
        }
    }

    pub(super) async fn ensure_monitor(&self, endpoint: &str) -> Result<(), WorkspaceError> {
        let mut monitor = self.monitor.lock().await;
        if monitor
            .as_ref()
            .is_some_and(|m| m.endpoint == endpoint && !m.task.is_finished())
        {
            return Ok(());
        }
        let mut ws = connect_cdp_socket(endpoint).await?;
        let mut initial_events = Vec::new();
        cdp_call_buffered(
            &mut ws,
            1,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            HTTP_TIMEOUT,
            Some(&mut initial_events),
        )
        .await?;
        let events = MonitorEvents {
            endpoint: endpoint.to_owned(),
            owners: Arc::clone(&self.tab_owners),
            events: self.ephemeral_tx.clone(),
        };
        for event in initial_events {
            events.handle_event(&event).await;
        }
        let task = tokio::spawn(events.run(ws));
        *monitor = Some(BrowserMonitor {
            endpoint: endpoint.to_owned(),
            task,
        });
        Ok(())
    }
}

async fn open_target(port: u16, url: Option<&str>) -> Result<CdpTargetInfo, WorkspaceError> {
    let item = cdp_create_tab(port, url).await?;
    parse_cdp_target(&item)
        .ok_or_else(|| WorkspaceError::Io("新建标签页未返回有效的 CDP 调试地址".into()))
}

/// 在原页面抓一帧，只判断能否渲染，避免读取或保存用户网页内容。
async fn page_renders(ws_url: &str, reset_blank: bool) -> bool {
    tokio::time::timeout(RENDER_PROBE_TIMEOUT, async {
        let Ok(url) = normalize_loopback_ws_url(ws_url) else {
            return false;
        };
        let Ok(mut ws) = connect_cdp_socket(&url).await else {
            return false;
        };
        let mut id = 1_u64;
        if reset_blank {
            let Ok(res) = cdp_call_once(
                &mut ws,
                id,
                "Page.navigate",
                json!({ "url": "about:blank" }),
                RENDER_PROBE_TIMEOUT,
            )
            .await
            else {
                return false;
            };
            if res.pointer("/result/errorText").is_some() {
                return false;
            }
            id += 1;
        }
        cdp_call_once(
            &mut ws,
            id,
            "Page.captureScreenshot",
            json!({"format": "jpeg", "quality": 30, "captureBeyondViewport": false}),
            RENDER_PROBE_TIMEOUT,
        )
        .await
        .ok()
        .and_then(|res| {
            res.pointer("/result/data")
                .and_then(Value::as_str)
                .map(|d| !d.is_empty())
        })
        .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

struct MonitorEvents {
    endpoint: String,
    owners: Arc<Mutex<TabOwnership>>,
    events: broadcast::Sender<EventEnvelope>,
}

impl MonitorEvents {
    async fn run(self, mut ws: CdpSocket) {
        while let Some(Ok(message)) = ws.next().await {
            let Message::Text(text) = message else {
                if matches!(message, Message::Close(_)) {
                    break;
                }
                continue;
            };
            if let Ok(event) = serde_json::from_str::<Value>(&text) {
                self.handle_event(&event).await;
            }
        }
    }

    async fn handle_event(&self, event: &Value) {
        let Some(params) = event.get("params") else {
            return;
        };
        if matches!(
            event.get("method").and_then(Value::as_str),
            Some("Target.targetCreated" | "Target.targetInfoChanged")
        ) {
            self.target_info(params).await;
        }
    }

    async fn target_info(&self, params: &Value) {
        let Some(target) = params
            .get("targetInfo")
            .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        else {
            return;
        };
        let Some(id) = target.get("targetId").and_then(Value::as_str) else {
            return;
        };
        let url = target.get("url").and_then(Value::as_str);
        let opener_id = target.get("openerId").and_then(Value::as_str);
        let opener_frame_id = target.get("openerFrameId").and_then(Value::as_str);
        let mut owners = self.owners.lock().await;
        if !owners.is_browser(&self.endpoint) {
            return;
        }
        if owners.owner_of(id).is_some() {
            if let Some(url) = url {
                owners.update_url(id, url);
            }
        } else if let Some(owner) = owners.claim_from_opener(id, opener_id, opener_frame_id, url) {
            let _ = self.events.send(EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(owner.clone()),
                event: Event::WebTargetsChanged {
                    owner_id: owner,
                    active_target_id: Some(id.to_owned()),
                },
            });
        }
    }
}

#[cfg(test)]
#[path = "web_lifecycle_tests.rs"]
mod tests;
