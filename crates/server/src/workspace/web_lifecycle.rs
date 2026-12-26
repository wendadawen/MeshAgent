//! Hub 托管隔离浏览器的实例生命周期：单一真源查询、实时事件监听（含关闭同步）、零标签/空闲自动退出与故障自愈。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use mesh_protocol::{CdpTargetInfo, WebBrowserInfo};
use serde_json::json;
use tokio::task::JoinHandle;

use super::ops::{run_cancel_safe, run_cancel_safe_unit};
use super::{CdpSocket, WebPreviewManager, connect_cdp_socket, now_millis};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    cdp_close_tab, cdp_create_tab, launch_managed_browser, probe_cdp_port,
};
use crate::workspace::web_cdp::parse_cdp_target;
use crate::workspace::web_http::{HTTP_TIMEOUT, cdp_browser_endpoint, cdp_list_targets};
use crate::workspace::web_window::{cdp_call_buffered, page_renders};

#[path = "web_monitor.rs"]
mod monitor;
use monitor::MonitorRunner;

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

fn empty_browser_info() -> WebBrowserInfo {
    WebBrowserInfo {
        port: 0,
        targets: Vec::new(),
    }
}

impl WebPreviewManager {
    /// 只读查询托管浏览器当前状态与全部存活页面；浏览器未运行时返回空清单，绝不触发冷启动。
    /// 若浏览器进程仍在运行但 CDP 瞬时繁忙，返回连接错误而非伪造 `port=0` 空清单，避免前端误踢回「文件」页。
    pub(in crate::workspace) async fn browser_status(
        &self,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let port = {
            let mut guard = self.browser.lock().await;
            if let Some(browser) = guard.as_mut() {
                if browser.is_running() {
                    browser.port
                } else {
                    guard.take();
                    self.clear_all_streams().await;
                    let _ = self.monitor.lock().await.take();
                    self.reset_browser_meta();
                    return Ok(empty_browser_info());
                }
            } else {
                return Ok(empty_browser_info());
            }
        };
        match cdp_list_targets(port).await {
            Ok(targets) => {
                self.sync_zero_tab_state(&targets);
                Ok(WebBrowserInfo { port, targets })
            }
            Err(err) => {
                let mut guard = self.browser.lock().await;
                let still_running = guard
                    .as_mut()
                    .is_some_and(|browser| browser.port == port && browser.is_running());
                if !still_running {
                    if guard.as_ref().is_some_and(|b| b.port == port) {
                        guard.take();
                        self.clear_all_streams().await;
                        let _ = self.monitor.lock().await.take();
                        self.reset_browser_meta();
                    }
                    return Ok(empty_browser_info());
                }
                Err(WorkspaceError::BrowserConnection(format!(
                    "浏览器繁忙，暂未返回标签列表: {err}"
                )))
            }
        }
    }

    /// 按需启动或复用 Hub 独占托管的隔离浏览器，返回当前全部存活页面清单（独立任务执行，RPC 取消安全）。
    pub(in crate::workspace) async fn ensure_browser(
        &self,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mgr = self.clone();
        run_cancel_safe(async move { mgr.ensure_browser_inner().await }).await
    }

    async fn ensure_browser_inner(&self) -> Result<WebBrowserInfo, WorkspaceError> {
        self.touch_activity();
        let mut guard = self.browser.lock().await;
        if let Some(browser) = guard.as_mut()
            && browser.is_running()
        {
            let port = browser.port;
            if !probe_cdp_port(port).await {
                drop(guard);
                self.recover_unhealthy_browser_inner(port, "").await;
                return Err(WorkspaceError::BrowserConnection(
                    "浏览器正在恢复，请重试连接".into(),
                ));
            }
            let targets = self.activate_browser(port).await?;
            // 复用处于零标签宽限期尾声的浏览器时续期宽限期，防止刚交付 Ok(port) 即被 Reaper 误杀。
            if self.zero_tab_since_ms.load(Ordering::Relaxed) > 0 {
                self.zero_tab_since_ms
                    .store(now_millis().max(1), Ordering::Relaxed);
            }
            return Ok(WebBrowserInfo { port, targets });
        }
        let had_old = guard.take().is_some();
        self.clear_all_streams().await;
        if had_old {
            let _ = self.monitor.lock().await.take();
        }
        self.reset_browser_meta();
        let launched = launch_managed_browser(&self.data_dir).await?;
        self.activate_fresh_browser(guard, launched).await
    }

    /// 写入新拉起的托管浏览器实例、同步 `last_port` 并完成激活；若激活失败在持锁下立即关停子进程，杜绝 exit 21 与僵尸 Chrome。
    pub(super) async fn activate_fresh_browser(
        &self,
        mut guard: tokio::sync::MutexGuard<
            '_,
            Option<crate::workspace::web_browser::ManagedBrowser>,
        >,
        launched: crate::workspace::web_browser::ManagedBrowser,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let port = launched.port;
        self.last_port.store(port, Ordering::Relaxed);
        *guard = Some(launched);
        match self.activate_browser(port).await {
            Ok(targets) => Ok(WebBrowserInfo { port, targets }),
            Err(err) => {
                self.shutdown_browser_locked(&mut guard, true).await;
                Err(err)
            }
        }
    }

    /// 绑定当前存活浏览器实例、启动实时事件监控与自动退出守卫，直接返回 Chrome 真实页面列表。
    pub(super) async fn activate_browser(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let endpoint = cdp_browser_endpoint(port).await?;
        let live = cdp_list_targets(port).await?;
        self.last_port.store(port, Ordering::Relaxed);
        let (is_fresh, had_prev) = {
            let mut ep = crate::util::lock_unpoisoned(&self.browser_endpoint);
            let had_prev = ep.is_some();
            let changed = ep.as_deref() != Some(endpoint.as_str());
            *ep = Some(endpoint.clone());
            (changed, had_prev)
        };
        if is_fresh {
            let mut quota = crate::util::lock_unpoisoned(&self.quota);
            if had_prev {
                // 浏览器实例端点已切换（例如崩溃重启），先清空旧实例的隔离上下文与标签归属账本。
                quota.clear();
            }
            quota.mark_boot_blanks(&live);
        }
        self.sync_zero_tab_state(&live);
        if let Err(err) = self.ensure_monitor(&endpoint, is_fresh).await {
            tracing::warn!(port, "监听 Chrome 标签事件失败: {err}");
        }
        Ok(live)
    }

    pub(in crate::workspace) async fn cdp_targets(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        let live = cdp_list_targets(port).await?;
        self.sync_zero_tab_state(&live);
        Ok(live)
    }

    /// 静默回收当前仍残留的冷启动空白占位页（需由调用方确保已存在其他存活页面，绝不误伤并发在途标签）。
    pub(super) async fn reap_boot_blanks(&self, keep_target_id: &str) {
        let _guard = self.browser.lock().await;
        let port = self.last_port.load(Ordering::Relaxed);
        if port == 0 {
            return;
        }
        self.reap_boot_blanks_locked(port, keep_target_id).await;
    }

    async fn reap_boot_blanks_locked(&self, port: u16, keep_target_id: &str) {
        let Ok(live) = cdp_list_targets(port).await else {
            return;
        };
        if live.len() <= 1 {
            return;
        }
        let protected = self.protected_target_ids().await;
        let to_close = {
            let mut quota = crate::util::lock_unpoisoned(&self.quota);
            quota.prune_missing(&live);
            quota.unowned_boot_blank_ids(&live, keep_target_id, &protected)
        };
        for bid in to_close {
            if cdp_close_tab(port, &bid).await.is_ok() {
                crate::util::lock_unpoisoned(&self.quota).remove_tab(&bid);
            }
        }
    }

    /// 汇总当前所有已附着及仍在途（未取消）的目标标签 ID，避免配额回收误关活跃标签或被已取消请求永久阻塞。
    pub(super) async fn protected_target_ids(&self) -> HashSet<String> {
        let mut active: HashSet<String> = self
            .cdp_tabs
            .lock()
            .await
            .values()
            .map(|h| h.target_id.clone())
            .collect();
        let mut pending = self.pending.lock().await;
        pending.retain(|_, req| !req.cancel.is_closed());
        active.extend(pending.values().map(|p| p.target_id.clone()));
        active
    }

    pub(super) async fn evict_tabs(&self, port: u16, evict_ids: Vec<String>) {
        let mut notified_owners = HashSet::new();
        for eid in evict_ids {
            match cdp_close_tab(port, &eid).await {
                Ok(()) => {
                    self.detach_target_streams(&eid).await;
                    if let Some(owner) =
                        crate::util::lock_unpoisoned(&self.quota).remove_tab_returning_owner(&eid)
                    {
                        notified_owners.insert(owner);
                    }
                }
                Err(err) => {
                    tracing::warn!(port, target_id = %eid, "配额回收关闭空闲标签页失败: {err}");
                }
            }
        }
        for owner in notified_owners {
            self.notify_targets_changed_for_owner(&owner, None);
        }
    }

    /// 供 CDP 代理在 AI 发起 `Target.createTarget` 前原子预占配额并回收空闲标签（并发在途请求计入配额）。
    pub(in crate::workspace) async fn reserve_ai_tab_quota(&self, owner_session_id: &str) {
        let mgr = self.clone();
        let owner = owner_session_id.to_owned();
        run_cancel_safe_unit(async move { mgr.reserve_ai_tab_quota_inner(&owner).await }).await;
    }

    /// 为指定会话打开或复用标签页，并在超出单会话/全局标签配额时自动回收最久未用的空闲非当前标签（RPC 取消安全）。
    pub async fn cdp_new_tab_for_session(
        &self,
        port: u16,
        url: Option<&str>,
        owner_session_id: &str,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let mgr = self.clone();
        let url_owned = url.map(str::to_owned);
        let owner = owner_session_id.to_owned();
        run_cancel_safe(async move {
            mgr.cdp_new_tab_for_session_inner(port, url_owned.as_deref(), &owner)
                .await
        })
        .await
    }

    async fn cdp_new_tab_for_session_inner(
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
        if let Ok(live) = cdp_list_targets(port).await {
            let protected = self.protected_target_ids().await;
            let (reused, evict_ids) = crate::util::lock_unpoisoned(&self.quota)
                .cdp_new_tab_quota_prepare(owner_session_id, &live, &protected, url.is_none(), now);
            if let Some(target) = reused {
                self.notify_targets_changed_for_owner(owner_session_id, Some(target.id.clone()));
                return Ok(target);
            }
            self.evict_tabs(port, evict_ids).await;
        }
        let mut blocked = self.blocked_loopback_ports();
        if !blocked.contains(&port) {
            blocked.push(port);
        }
        let target = open_target(port, url, &blocked).await?;
        crate::util::lock_unpoisoned(&self.quota).record_tab(&target.id, owner_session_id, now);
        self.reap_boot_blanks_locked(port, &target.id).await;
        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        self.notify_targets_changed_for_owner(owner_session_id, Some(target.id.clone()));
        Ok(target)
    }

    pub(super) fn reset_browser_meta(&self) {
        self.last_port.store(0, Ordering::Relaxed);
        self.zero_tab_since_ms.store(0, Ordering::Relaxed);
        *crate::util::lock_unpoisoned(&self.browser_endpoint) = None;
        crate::util::lock_unpoisoned(&self.quota).clear();
    }

    fn sync_zero_tab_state(&self, live_targets: &[CdpTargetInfo]) {
        let has_real = crate::util::lock_unpoisoned(&self.quota).has_real_tabs(live_targets);
        if !has_real {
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

    /// 浏览器进程外部退出（如用户 ⌘Q 退出 Chrome）时在持锁下立即清理状态与推流，再广播空清单。
    async fn handle_browser_exited(&self, endpoint: &str) {
        let should_clear = {
            let mut guard = self.browser.lock().await;
            let same =
                crate::util::lock_unpoisoned(&self.browser_endpoint).as_deref() == Some(endpoint);
            if same {
                guard.take();
                self.clear_all_streams().await;
                self.reset_browser_meta();
            }
            same
        };
        if should_clear {
            self.notify_targets_changed(None);
        }
    }

    /// 检查是否满足零标签宽限超时或长时间空闲，满足则在持 `self.browser` 锁下优雅退出 Chrome 并返回 true。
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

        let mut guard = self.browser.lock().await;
        if crate::util::lock_unpoisoned(&self.browser_endpoint).as_deref() != Some(endpoint) {
            return true;
        }
        let Some(browser) = guard.as_mut() else {
            self.reset_browser_meta();
            return true;
        };
        let port = browser.port;
        if !browser.is_running() {
            guard.take();
            self.clear_all_streams().await;
            self.reset_browser_meta();
            drop(guard);
            self.notify_targets_changed(None);
            return true;
        }
        // 在持锁下二次核实实时页面数（排除未认领的冷启动空白占位页），避免与并发 cdp_new_tab 竞争误杀。
        if zero_due {
            match cdp_list_targets(port).await {
                Ok(live) if crate::util::lock_unpoisoned(&self.quota).has_real_tabs(&live) => {
                    self.zero_tab_since_ms.store(0, Ordering::Relaxed);
                    return false;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(port, "自动退出前核实存活标签失败，暂缓关闭: {err}");
                    return false;
                }
            }
        } else if now_millis().saturating_sub(self.last_activity_ms.load(Ordering::Relaxed))
            < idle_limit
            || self.has_attached_streams().await
        {
            return false;
        }
        tracing::info!(
            reason = if zero_due { "zero_tabs" } else { "idle" },
            "托管浏览器无存活标签或已空闲超时，自动优雅退出释放内存"
        );
        if !self.shutdown_browser_locked(&mut guard, false).await {
            return false;
        }
        drop(guard);
        self.notify_targets_changed(None);
        true
    }

    pub(super) async fn check_instance(&self, port: u16) -> Result<(), WorkspaceError> {
        if port > 0 && self.last_port.load(Ordering::Relaxed) == port {
            let endpoint = cdp_browser_endpoint(port).await?;
            if crate::util::lock_unpoisoned(&self.browser_endpoint).as_deref()
                == Some(endpoint.as_str())
            {
                return Ok(());
            }
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器实例已变更，请重新连接".into(),
        ))
    }

    /// 先判定单页故障，确认托管浏览器失去整体渲染能力后才重启子进程并通知客户端刷新（独立任务执行，取消安全）。
    pub(super) async fn recover_unhealthy_browser(&self, port: u16, failed_target: &str) {
        let mgr = self.clone();
        let failed = failed_target.to_owned();
        run_cancel_safe_unit(async move {
            mgr.recover_unhealthy_browser_inner(port, &failed).await;
        })
        .await;
    }

    async fn recover_unhealthy_browser_inner(&self, port: u16, failed_target: &str) {
        let mut guard = self.browser.lock().await;
        if !guard.as_ref().is_some_and(|browser| browser.port == port) {
            return;
        }
        let now_ms = now_millis();
        if now_ms.saturating_sub(self.last_recover_ms.load(Ordering::Relaxed)) < RECOVER_COOLDOWN_MS
        {
            return;
        }

        if let Ok(targets) = cdp_list_targets(port).await {
            if let Some(target) = targets
                .iter()
                .find(|t| t.id == failed_target && t.url == "about:blank")
                && page_renders(&target.ws_url, true, RENDER_PROBE_TIMEOUT).await
            {
                let owner = crate::util::lock_unpoisoned(&self.quota)
                    .owner_of(&target.id)
                    .map(str::to_owned);
                if let Some(owner) = owner.filter(|s| !s.is_empty()) {
                    self.notify_targets_changed_for_owner(&owner, Some(target.id.clone()));
                }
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
        if let Ok(item) = cdp_create_tab(port, None, &[]).await
            && let Some(probe) = parse_cdp_target(&item)
        {
            crate::util::lock_unpoisoned(&self.quota).mark_boot_blank_id(&probe.id);
            let healthy = page_renders(&probe.ws_url, false, RENDER_PROBE_TIMEOUT).await;
            match cdp_close_tab(port, &probe.id).await {
                Ok(()) => crate::util::lock_unpoisoned(&self.quota).remove_tab(&probe.id),
                Err(err) => {
                    tracing::warn!(port, probe_id = %probe.id, "关闭探活页失败，保留为 boot_blank: {err}");
                }
            }
            if healthy {
                return;
            }
        }

        if !self.shutdown_browser_locked(&mut guard, true).await {
            return;
        }
        // 仅在确认整体渲染失效并实际执行重启时消耗冷却期，避免单页健康探测锁死后续真恢复。
        self.last_recover_ms.store(now_millis(), Ordering::Relaxed);
        tracing::warn!(port, "已确认托管浏览器渲染故障并正常退出，正在重新拉起");
        let launched = match launch_managed_browser(&self.data_dir).await {
            Ok(launched) => launched,
            Err(err) => {
                drop(guard);
                self.notify_targets_changed(None);
                tracing::error!("托管浏览器恢复失败: {err}");
                return;
            }
        };
        match self.activate_fresh_browser(guard, launched).await {
            Ok(_) => {
                self.notify_targets_changed(None);
            }
            Err(err) => {
                self.notify_targets_changed(None);
                tracing::error!("激活恢复后的托管浏览器失败: {err}");
            }
        }
    }

    pub(super) async fn ensure_monitor(
        &self,
        endpoint: &str,
        mark_initial_blanks: bool,
    ) -> Result<(), WorkspaceError> {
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
            last_info_notify: HashMap::new(),
            dirty_info_owners: HashMap::new(),
        };
        for event in &initial_events {
            runner.handle_event(event, true, mark_initial_blanks).await;
        }
        let has_real = {
            let quota = crate::util::lock_unpoisoned(&self.quota);
            runner
                .live_pages
                .iter()
                .any(|tid| !quota.is_unowned_boot_blank(tid))
        };
        if !has_real {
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

async fn open_target(
    port: u16,
    url: Option<&str>,
    blocked_loopback_ports: &[u16],
) -> Result<CdpTargetInfo, WorkspaceError> {
    let item = cdp_create_tab(port, url, blocked_loopback_ports).await?;
    parse_cdp_target(&item)
        .ok_or_else(|| WorkspaceError::Io("新建标签页未返回有效的 CDP 调试地址".into()))
}

#[cfg(test)]
#[path = "web_lifecycle_tests.rs"]
mod tests;
