//! Hub 托管隔离浏览器的实例生命周期：单一真源查询、实时事件监听（含关闭同步）、零标签/空闲自动退出与故障自愈。

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use mesh_protocol::{CdpTargetInfo, WebBrowserInfo, WebCdpNavAction};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::{CdpSocket, WebPreviewManager, connect_cdp_socket, now_millis};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    ManagedBrowser, cdp_close_tab, cdp_create_tab, launch_managed_browser, probe_cdp_port,
};
use crate::workspace::web_cdp::parse_cdp_target;
use crate::workspace::web_http::{
    HTTP_TIMEOUT, cdp_browser_endpoint, cdp_list_targets, cdp_version_json, validate_target_id,
};
use crate::workspace::web_window::{cdp_call_buffered, focus_page_in_window, page_renders};

const RECOVER_COOLDOWN_MS: u64 = 15_000;
const RENDER_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const INFO_NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const REAPER_MAX_SLEEP_MS: u64 = 30_000;

pub(super) struct BrowserMonitor {
    endpoint: String,
    task: JoinHandle<()>,
}

impl Drop for BrowserMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn empty_browser_info() -> WebBrowserInfo {
    WebBrowserInfo {
        port: 0,
        targets: Vec::new(),
        headed: false,
    }
}

impl WebPreviewManager {
    /// 只读查询托管浏览器当前状态与全部存活页面；浏览器未运行时直接返回空清单，绝不触发冷启动。
    pub async fn browser_status(&self) -> WebBrowserInfo {
        let (port, headed) = {
            let mut guard = self.browser.lock().await;
            if let Some(browser) = guard.as_mut() {
                if browser.is_running() {
                    (browser.port, browser.headed)
                } else {
                    guard.take();
                    self.reset_browser_meta().await;
                    return empty_browser_info();
                }
            } else {
                return empty_browser_info();
            }
        };
        if !probe_cdp_port(port).await {
            return empty_browser_info();
        }
        let Ok(targets) = self.raw_cdp_targets(port).await else {
            return empty_browser_info();
        };
        self.sync_zero_tab_state(targets.is_empty());
        WebBrowserInfo {
            port,
            targets,
            headed,
        }
    }

    /// 按需启动或复用 Hub 独占托管的隔离浏览器，返回当前全部存活页面清单。
    pub async fn ensure_browser(&self) -> Result<WebBrowserInfo, WorkspaceError> {
        self.touch_activity();
        let mut guard = self.browser.lock().await;
        let (port, headed) = if let Some(browser) = guard.as_mut()
            && browser.is_running()
        {
            let (port, headed) = (browser.port, browser.headed);
            if !probe_cdp_port(port).await {
                drop(guard);
                self.recover_unhealthy_browser(port, "").await;
                return Err(WorkspaceError::BrowserConnection(
                    "浏览器正在恢复，请重试连接".into(),
                ));
            }
            (port, headed)
        } else {
            guard.take();
            let launched = launch_managed_browser(&self.data_dir).await?;
            let (port, headed) = (launched.port, launched.headed);
            *guard = Some(launched);
            (port, headed)
        };
        let targets = self.activate_browser(port).await?;
        Ok(WebBrowserInfo {
            port,
            targets,
            headed,
        })
    }

    /// 绑定当前存活浏览器实例、启动实时事件监控与自动退出守卫，直接返回 Chrome 真实页面列表。
    pub(super) async fn activate_browser(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let endpoint = self.browser_endpoint_for_port(port).await?;
        let live = self.raw_cdp_targets(port).await?;
        self.last_port.store(port, Ordering::Relaxed);
        *self.browser_endpoint.lock().await = Some(endpoint.clone());
        self.sync_zero_tab_state(live.is_empty());
        if let Err(err) = self.ensure_monitor(&endpoint).await {
            tracing::warn!(port, "监听 Chrome 标签事件失败: {err}");
        }
        Ok(live)
    }

    pub async fn cdp_targets(&self, port: u16) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        let live = self.raw_cdp_targets(port).await?;
        self.sync_zero_tab_state(live.is_empty());
        Ok(live)
    }

    pub async fn cdp_new_tab(
        &self,
        port: u16,
        url: Option<&str>,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        self.cdp_new_tab_for_session(port, url, "").await
    }

    /// 为指定会话打开或复用标签页，并在超出单会话/全局标签配额时自动回收最久未用的空闲非当前标签。
    pub async fn cdp_new_tab_for_session(
        &self,
        port: u16,
        url: Option<&str>,
        owner_session_id: &str,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        self.touch_activity();
        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        let now = now_millis();
        if let Ok(live) = self.raw_cdp_targets(port).await {
            let active: HashSet<String> = self
                .cdp_tabs
                .lock()
                .await
                .values()
                .map(|h| h.target_id.clone())
                .collect();
            let (reused, evict_ids) = self.quota.lock().await.cdp_new_tab_quota_prepare(
                owner_session_id,
                &live,
                &active,
                url.is_none(),
                now,
            );
            if let Some(target) = reused {
                self.notify_targets_changed(Some(target.id.clone()));
                return Ok(target);
            }
            for eid in evict_ids {
                let _ = cdp_close_tab(port, &eid).await;
            }
        }
        let target = open_target(port, url).await?;
        self.quota
            .lock()
            .await
            .record_tab(&target.id, owner_session_id, now);
        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        self.notify_targets_changed(Some(target.id.clone()));
        Ok(target)
    }

    pub async fn cdp_close_tab(&self, port: u16, target_id: &str) -> Result<(), WorkspaceError> {
        let safe_id = validate_target_id(target_id)?;
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        self.detach_target_streams(safe_id).await;
        cdp_close_tab(port, safe_id).await?;
        self.notify_targets_changed(None);
        if self
            .raw_cdp_targets(port)
            .await
            .is_ok_and(|live| live.is_empty())
        {
            self.arm_zero_tab_timer();
        }
        Ok(())
    }

    /// 在宿主机真实 Chrome 窗口中聚焦指定标签页，可选顺带执行导航动作。
    pub async fn focus_browser_tab(
        &self,
        port: u16,
        target_id: &str,
        action: Option<WebCdpNavAction>,
    ) -> Result<(), WorkspaceError> {
        self.touch_activity();
        let safe_id = validate_target_id(target_id)?;
        let (page_ws, browser_ws, chrome_pid) = {
            let guard = self.browser.lock().await;
            self.check_instance(port).await?;
            let live = self.raw_cdp_targets(port).await?;
            let target = live
                .into_iter()
                .find(|t| t.id == safe_id)
                .ok_or_else(|| WorkspaceError::BrowserConnection("网页标签已关闭".into()))?;
            let bws = self.browser_endpoint_for_port(port).await.ok();
            let pid = guard
                .as_ref()
                .filter(|b| b.headed)
                .and_then(ManagedBrowser::pid);
            (target.ws_url, bws, pid)
        };
        let navigated = action.is_some();
        focus_page_in_window(browser_ws.as_deref(), safe_id, &page_ws, action, chrome_pid).await?;
        if navigated {
            self.notify_targets_changed(Some(safe_id.to_owned()));
        }
        Ok(())
    }

    async fn reset_browser_meta(&self) {
        self.last_port.store(0, Ordering::Relaxed);
        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        *self.browser_endpoint.lock().await = None;
    }

    fn sync_zero_tab_state(&self, empty: bool) {
        if empty {
            self.arm_zero_tab_timer();
        } else {
            self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn arm_zero_tab_timer(&self) {
        let now = now_millis().max(1);
        let _ =
            self.zero_tab_since_ms
                .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.reaper_wake.notify_one();
    }

    /// 浏览器进程外部退出（如用户 ⌘Q 退出 Chrome）时立即清理状态并广播空清单。
    async fn handle_browser_exited(&self, endpoint: &str) {
        let should_clear = {
            let mut guard = self.browser.lock().await;
            let same = self.browser_endpoint.lock().await.as_deref() == Some(endpoint);
            if same {
                guard.take();
                self.reset_browser_meta().await;
            }
            same
        };
        if should_clear {
            self.clear_all_streams().await;
            self.notify_targets_changed(None);
        }
    }

    /// 检查是否满足零标签宽限超时或长时间空闲，满足则直接优雅退出 Chrome 并返回 true（由监控任务自行退出）。
    async fn maybe_auto_shutdown(&self, endpoint: &str) -> bool {
        let now = now_millis();
        let zero_since = self.zero_tab_since_ms.load(Ordering::Relaxed);
        let zero_grace = self.zero_tab_grace_ms.load(Ordering::Relaxed);
        let idle_limit = self.idle_shutdown_ms.load(Ordering::Relaxed);
        let last_active = self.last_activity_ms.load(Ordering::Relaxed);

        let zero_due = zero_since > 0 && now.saturating_sub(zero_since) >= zero_grace;
        let idle_due = idle_limit > 0 && now.saturating_sub(last_active) >= idle_limit;
        if !zero_due && !idle_due {
            return false;
        }
        if !zero_due && self.has_attached_streams().await {
            self.touch_activity();
            return false;
        }

        let managed = {
            let mut guard = self.browser.lock().await;
            if self.browser_endpoint.lock().await.as_deref() != Some(endpoint) {
                return true;
            }
            let Some(browser) = guard.as_mut() else {
                self.reset_browser_meta().await;
                return true;
            };
            let port = browser.port;
            if !browser.is_running() {
                guard.take();
                self.reset_browser_meta().await;
                self.clear_all_streams().await;
                self.notify_targets_changed(None);
                return true;
            }
            // 在持锁下二次核实实时页面数，避免与并发 cdp_new_tab 竞争误杀。
            if zero_due {
                match self.raw_cdp_targets(port).await {
                    Ok(live) if !live.is_empty() => {
                        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
                        return false;
                    }
                    _ => {}
                }
            } else if now_millis().saturating_sub(self.last_activity_ms.load(Ordering::Relaxed))
                < idle_limit
                || self.has_attached_streams().await
            {
                return false;
            }
            self.reset_browser_meta().await;
            guard.take()
        };

        self.clear_all_streams().await;
        if let Some(mut b) = managed {
            tracing::info!(
                reason = if zero_due { "zero_tabs" } else { "idle" },
                "托管浏览器无存活标签或已空闲超时，自动优雅退出释放内存"
            );
            b.shutdown().await;
        }
        self.notify_targets_changed(None);
        true
    }

    async fn check_instance(&self, port: u16) -> Result<(), WorkspaceError> {
        if port > 0 && self.last_port.load(Ordering::Relaxed) == port {
            let endpoint = cdp_browser_endpoint(port).await?;
            if self.browser_endpoint.lock().await.as_deref() == Some(endpoint.as_str()) {
                return Ok(());
            }
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器实例已变更，请重新连接".into(),
        ))
    }

    async fn browser_endpoint_for_port(&self, port: u16) -> Result<String, WorkspaceError> {
        cdp_browser_endpoint(port).await
    }

    pub(in crate::workspace) async fn browser_version_json(
        &self,
        port: u16,
    ) -> Result<Value, WorkspaceError> {
        cdp_version_json(port).await
    }

    pub(super) async fn raw_cdp_targets(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        cdp_list_targets(port).await
    }

    /// 先判定单页故障，确认托管浏览器失去整体渲染能力后才重启子进程并通知客户端刷新。
    pub(super) async fn recover_unhealthy_browser(&self, port: u16, failed_target: &str) {
        let mut guard = self.browser.lock().await;
        if self.last_port.load(Ordering::Relaxed) != port
            || guard.as_ref().is_some_and(|browser| browser.port != port)
        {
            return;
        }
        let now_ms = now_millis();
        if now_ms.saturating_sub(self.last_recover_ms.load(Ordering::Relaxed)) < RECOVER_COOLDOWN_MS
        {
            return;
        }
        self.last_recover_ms.store(now_ms, Ordering::Relaxed);

        if let Ok(targets) = self.raw_cdp_targets(port).await {
            if let Some(target) = targets
                .iter()
                .find(|t| t.id == failed_target && t.url == "about:blank")
                && page_renders(&target.ws_url, true, RENDER_PROBE_TIMEOUT).await
            {
                self.notify_targets_changed(Some(target.id.clone()));
                return;
            }
            for target in targets.iter().filter(|t| t.id != failed_target).take(3) {
                if page_renders(&target.ws_url, false, RENDER_PROBE_TIMEOUT).await {
                    tracing::warn!(port, "其它页面渲染正常，保留托管浏览器");
                    return;
                }
            }
        }
        if guard.is_none() {
            return;
        }
        if let Ok(item) = cdp_create_tab(port, None).await
            && let Some(probe) = parse_cdp_target(&item)
        {
            let healthy = page_renders(&probe.ws_url, false, RENDER_PROBE_TIMEOUT).await;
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
        tracing::warn!(port, "已确认托管浏览器渲染故障并正常退出，正在重新拉起");
        let launched = match launch_managed_browser(&self.data_dir).await {
            Ok(launched) => launched,
            Err(err) => {
                self.reset_browser_meta().await;
                self.notify_targets_changed(None);
                tracing::error!("托管浏览器恢复失败: {err}");
                return;
            }
        };
        let next_port = launched.port;
        *guard = Some(launched);
        match self.activate_browser(next_port).await {
            Ok(targets) => {
                self.notify_targets_changed(targets.first().map(|t| t.id.clone()));
            }
            Err(err) => tracing::error!("激活恢复后的托管浏览器失败: {err}"),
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
        let mut runner = MonitorRunner {
            endpoint: endpoint.to_owned(),
            mgr: self.clone(),
            live_pages: HashSet::new(),
            last_info_notify: None,
        };
        for event in &initial_events {
            runner.handle_event(event, true).await;
        }
        if runner.live_pages.is_empty() {
            self.arm_zero_tab_timer();
        }
        let task = tokio::spawn(runner.run(ws));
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

struct MonitorRunner {
    endpoint: String,
    mgr: WebPreviewManager,
    live_pages: HashSet<String>,
    last_info_notify: Option<Instant>,
}

impl MonitorRunner {
    fn next_reaper_sleep(&self) -> Duration {
        let zero_since = self.mgr.zero_tab_since_ms.load(Ordering::Relaxed);
        let zero_grace = self.mgr.zero_tab_grace_ms.load(Ordering::Relaxed);
        let idle_limit = self.mgr.idle_shutdown_ms.load(Ordering::Relaxed);
        let mut ms = REAPER_MAX_SLEEP_MS;
        if zero_since > 0 {
            let elapsed = now_millis().saturating_sub(zero_since);
            ms = ms.min(zero_grace.saturating_sub(elapsed).max(25));
        }
        if idle_limit > 0 {
            let elapsed =
                now_millis().saturating_sub(self.mgr.last_activity_ms.load(Ordering::Relaxed));
            ms = ms.min(idle_limit.saturating_sub(elapsed).max(25));
        }
        Duration::from_millis(ms)
    }

    async fn run(mut self, mut ws: CdpSocket) {
        loop {
            let sleep_for = self.next_reaper_sleep();
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<Value>(&text) {
                            self.handle_event(&event, false).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        self.mgr.handle_browser_exited(&self.endpoint).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                },
                _ = self.mgr.reaper_wake.notified() => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
                _ = tokio::time::sleep(sleep_for) => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
            }
        }
    }

    async fn handle_event(&mut self, event: &Value, initial: bool) {
        let (Some(method), Some(params)) = (
            event.get("method").and_then(Value::as_str),
            event.get("params"),
        ) else {
            return;
        };
        match method {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let Some(id) = page_target_id(params) else {
                    return;
                };
                self.live_pages.insert(id.to_owned());
                self.mgr.zero_tab_since_ms.store(0, Ordering::Relaxed);
                if initial {
                    return;
                }
                self.mgr.touch_activity();
                if method == "Target.targetCreated" {
                    self.mgr.notify_targets_changed(Some(id.to_owned()));
                } else {
                    let now = Instant::now();
                    if self
                        .last_info_notify
                        .is_none_or(|t| now.duration_since(t) >= INFO_NOTIFY_DEBOUNCE)
                    {
                        self.last_info_notify = Some(now);
                        self.mgr.notify_targets_changed(None);
                    }
                }
            }
            "Target.targetDestroyed" => {
                let Some(id) = params.get("targetId").and_then(Value::as_str) else {
                    return;
                };
                if self.live_pages.remove(id) {
                    self.mgr.detach_target_streams(id).await;
                    self.mgr.notify_targets_changed(None);
                    if self.live_pages.is_empty() {
                        self.mgr.arm_zero_tab_timer();
                    }
                }
            }
            _ => {}
        }
    }
}

fn page_target_id(params: &Value) -> Option<&str> {
    let target = params
        .get("targetInfo")
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))?;
    target
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
#[path = "web_lifecycle_tests.rs"]
mod tests;
