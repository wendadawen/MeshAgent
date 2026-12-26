//! `WebPreviewManager` 的归属隔离、AI 光标与选中文本提取扩展方法。

use std::future::Future;
use std::path::Path;
use std::sync::atomic::Ordering;

use mesh_protocol::{CdpTargetInfo, Event, WebBrowserInfo, WebPointerAction};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{WebPreviewManager, detach_matching, now_millis};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{ManagedBrowser, cdp_close_tab, probe_cdp_port};
use crate::workspace::web_http::{cdp_list_targets, validate_target_id};
use crate::workspace::web_stream::CdpControl;
use crate::workspace::web_window::cdp_dispose_browser_contexts;

/// 在独立任务中完成带副作用的浏览器生命周期操作，防止 Link 断连取消 RPC Future 时泄漏进程组或留半初始化状态。
pub(super) async fn run_cancel_safe<T, Fut>(fut: Fut) -> Result<T, WorkspaceError>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, WorkspaceError>> + Send + 'static,
{
    tokio::spawn(fut)
        .await
        .map_err(|err| WorkspaceError::Io(format!("浏览器生命周期任务异常终止: {err}")))?
}

pub(super) async fn run_cancel_safe_unit<Fut>(fut: Fut)
where
    Fut: Future<Output = ()> + Send + 'static,
{
    let _ = tokio::spawn(fut).await;
}

#[derive(Default)]
struct TabsCloseOutcome {
    closed_ids: Vec<String>,
    all_closed: bool,
    remaining_empty: bool,
    browser_gone: bool,
}

impl WebPreviewManager {
    pub(in crate::workspace) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 登记本机 `WebCdpProxy` 监听端口，纳入浏览器导航与 `Fetch.continueRequest` SSRF 禁访集合。
    pub(in crate::workspace) fn set_proxy_port(&self, port: u16) {
        self.proxy_port.store(port, Ordering::Relaxed);
    }

    /// 汇总当前已知禁止浏览器页面访问的 Hub 内部回环端口（上游 Chrome CDP 端口、`WebCdpProxy` 端口与默认 Hub 网关端口 39771）。
    pub(in crate::workspace) fn blocked_loopback_ports(&self) -> Vec<u16> {
        const DEFAULT_HUB_GATEWAY_PORT: u16 = 39771;
        let mut ports = Vec::with_capacity(3);
        let chrome = self.last_port.load(Ordering::Relaxed);
        if chrome > 0 {
            ports.push(chrome);
        }
        let proxy = self.proxy_port.load(Ordering::Relaxed);
        if proxy > 0 && !ports.contains(&proxy) {
            ports.push(proxy);
        }
        if !ports.contains(&DEFAULT_HUB_GATEWAY_PORT) {
            ports.push(DEFAULT_HUB_GATEWAY_PORT);
        }
        ports
    }

    /// 只回收本连接仍持有的实况流，不影响页面及其他连接接管的新一代流。
    pub async fn detach_for_conn(&self, conn_id: Uuid) {
        let mut map = self.cdp_tabs.lock().await;
        self.pending
            .lock()
            .await
            .retain(|_, req| req.conn_id != conn_id);
        detach_matching(&mut map, |handle| handle.conn_id == conn_id);
        self.frames.lock().await.remove(&conn_id);
    }

    pub async fn cdp_detach_for_conn(&self, conn_id: Uuid, tab_id: &str) {
        let key = (conn_id, tab_id.to_owned());
        let mut map = self.cdp_tabs.lock().await;
        self.pending.lock().await.remove(&key);
        map.remove(&key);
    }

    pub(in crate::workspace) fn current_browser_ws_path(&self) -> Option<String> {
        let ep = crate::util::lock_unpoisoned(&self.browser_endpoint).clone()?;
        let idx = ep.find("/devtools/")?;
        Some(ep[idx + 1..].trim_end_matches('/').to_owned())
    }

    /// 精确核实目标标签是否归属指定根会话（用于 `web_proxy` 严格隔离）。
    pub(in crate::workspace) fn is_target_strictly_owned_by(
        &self,
        target_id: &str,
        owner_id: &str,
    ) -> bool {
        if owner_id.is_empty() {
            return false;
        }
        crate::util::lock_unpoisoned(&self.quota).owner_of(target_id) == Some(owner_id)
    }

    /// 登记 `browserContextId -> owner_id` 归属关系。
    pub(in crate::workspace) fn record_browser_context_owner(
        &self,
        context_id: &str,
        owner_id: &str,
    ) {
        crate::util::lock_unpoisoned(&self.quota).record_browser_context(context_id, owner_id);
    }

    /// 校验 `browserContextId` 是否严格归属指定根会话。
    pub(in crate::workspace) fn is_browser_context_owned_by(
        &self,
        context_id: &str,
        owner_id: &str,
    ) -> bool {
        crate::util::lock_unpoisoned(&self.quota).is_browser_context_owned_by(context_id, owner_id)
    }

    /// 销毁成功后移除 `browserContextId` 归属记录。
    pub(in crate::workspace) fn remove_browser_context(&self, context_id: &str) {
        crate::util::lock_unpoisoned(&self.quota).remove_browser_context(context_id);
    }

    /// 若 `opener_id` 归属 `owner_id` 且 `target_id` 尚未归属其他会话，则继承登记归属（复用单一真源 `try_inherit_owner`）。
    pub(in crate::workspace) fn try_inherit_tab_owner(
        &self,
        target_id: &str,
        opener_id: &str,
        owner_id: &str,
    ) -> bool {
        !owner_id.is_empty()
            && crate::util::lock_unpoisoned(&self.quota)
                .try_inherit_owner(target_id, opener_id, now_millis())
                .as_deref()
                == Some(owner_id)
    }

    /// 若 `context_id` 归属 `owner_id` 且 `target_id` 尚未归属其他会话，则按隔离上下文继承归属（兼容 `noopener` 弹窗）。
    pub(in crate::workspace) fn try_inherit_tab_owner_by_context(
        &self,
        target_id: &str,
        context_id: &str,
        owner_id: &str,
    ) -> bool {
        !owner_id.is_empty()
            && crate::util::lock_unpoisoned(&self.quota)
                .try_inherit_owner_by_context(target_id, context_id, now_millis())
                .as_deref()
                == Some(owner_id)
    }

    /// 精确核实标签严格归属指定根会话（冷启动占位页、探活页或他会话标签一律拒绝）。
    pub(super) fn verify_target_owner(
        &self,
        target_id: &str,
        owner_id: &str,
    ) -> Result<(), WorkspaceError> {
        if owner_id.is_empty() {
            return Err(WorkspaceError::InvalidPath("缺少关联会话".into()));
        }
        if self.is_target_strictly_owned_by(target_id, owner_id) {
            Ok(())
        } else {
            Err(WorkspaceError::InvalidPath(
                "安全限制：无权操作未归属当前会话的浏览器标签".into(),
            ))
        }
    }

    /// 仅向指定根会话广播标签变更（`owner_id` 为空时退回全局广播）。
    pub(super) fn notify_targets_changed_for_owner(
        &self,
        owner_id: &str,
        active_target_id: Option<String>,
    ) {
        if owner_id.is_empty() {
            self.notify_targets_changed(active_target_id);
            return;
        }
        self.emit_event(
            Some(owner_id.to_owned()),
            Event::WebTargetsChanged {
                owner_id: owner_id.to_owned(),
                active_target_id,
            },
        );
    }

    /// 按可选会话归属过滤托管浏览器只读状态：传入 `owner_id` 时仅返回严格归属该会话的标签；未传时仅返回端口与空标签列表。
    pub async fn browser_status_for_owner(
        &self,
        owner_id: Option<&str>,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut info = self.browser_status().await?;
        match owner_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(owner) => info
                .targets
                .retain(|t| self.is_target_strictly_owned_by(&t.id, owner)),
            None => info.targets.clear(),
        }
        Ok(info)
    }

    /// 按需拉起或复用托管浏览器，并仅返回严格归属 `owner_id` 的存活页面（绝不泄露冷启动空白页或他会话标签）。
    pub async fn ensure_browser_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut info = self.ensure_browser().await?;
        info.targets
            .retain(|t| self.is_target_strictly_owned_by(&t.id, owner_id));
        Ok(info)
    }

    /// 会话侧一键清空并按需关闭托管浏览器（RPC 取消安全，持 `self.browser` 锁完成优雅关停）。
    pub async fn close_browser_for_owner(&self, owner_id: &str) -> Result<(), WorkspaceError> {
        if owner_id.is_empty() {
            return Err(WorkspaceError::InvalidPath("缺少关联会话".into()));
        }
        let mgr = self.clone();
        let owner = owner_id.to_owned();
        run_cancel_safe(async move { mgr.close_browser_for_owner_inner(&owner).await }).await
    }

    async fn close_browser_for_owner_inner(&self, owner_id: &str) -> Result<(), WorkspaceError> {
        let mut guard = self.browser.lock().await;
        if let Some(browser) = guard.as_ref() {
            let port = browser.port;
            let live_opt = cdp_list_targets(port).await.ok();
            let (other_has_tabs, own_tabs, own_contexts) = {
                let mut quota = crate::util::lock_unpoisoned(&self.quota);
                if let Some(live) = live_opt {
                    quota.prune_missing(&live);
                }
                let other = quota.has_other_owner_tabs(owner_id);
                let own = if other {
                    quota.session_tab_ids(owner_id)
                } else {
                    Vec::new()
                };
                let ctxs = if other {
                    quota.session_context_ids(owner_id)
                } else {
                    Vec::new()
                };
                (other, own, ctxs)
            };
            // 其他活跃会话仍持有标签时，仅关闭当前会话自己的全部标签并核实真正消失后再清理账本与隔离上下文。
            if other_has_tabs {
                let outcome = self
                    .close_and_confirm_tabs(&mut guard, port, &own_tabs)
                    .await;
                if outcome.browser_gone {
                    drop(guard);
                    self.notify_targets_changed(None);
                    return Ok(());
                }
                for tid in &outcome.closed_ids {
                    self.detach_target_streams(tid).await;
                    crate::util::lock_unpoisoned(&self.quota).remove_tab(tid);
                }
                if outcome.all_closed && !own_contexts.is_empty() {
                    let disposed = cdp_dispose_browser_contexts(port, &own_contexts).await;
                    let mut quota = crate::util::lock_unpoisoned(&self.quota);
                    for ctx_id in disposed {
                        quota.remove_browser_context(&ctx_id);
                    }
                }
                if outcome.remaining_empty {
                    self.arm_zero_tab_timer();
                }
                self.notify_targets_changed_for_owner(owner_id, None);
                return Ok(());
            }
        }
        self.shutdown_browser_locked(&mut guard, true).await;
        drop(guard);
        self.notify_targets_changed(None);
        Ok(())
    }

    /// 列出严格归属指定根会话的存活标签页（过滤掉冷启动空白占位页、探活页与他会话标签）。
    pub async fn cdp_targets_for_owner(
        &self,
        port: u16,
        owner_id: &str,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let live = self.cdp_targets(port).await?;
        Ok(live
            .into_iter()
            .filter(|t| self.is_target_strictly_owned_by(&t.id, owner_id))
            .collect())
    }

    /// 关闭严格归属指定根会话的标签页（RPC 取消安全，确认页面从 `/json/list` 消失后再清理账本与实况流）。
    pub async fn cdp_close_tab_for_owner(
        &self,
        port: u16,
        target_id: &str,
        owner_id: &str,
    ) -> Result<(), WorkspaceError> {
        let safe_id = validate_target_id(target_id)?.to_owned();
        let mgr = self.clone();
        let owner = owner_id.to_owned();
        run_cancel_safe(async move {
            mgr.cdp_close_tab_for_owner_inner(port, &safe_id, &owner)
                .await
        })
        .await
    }

    async fn cdp_close_tab_for_owner_inner(
        &self,
        port: u16,
        safe_id: &str,
        owner_id: &str,
    ) -> Result<(), WorkspaceError> {
        let mut guard = self.browser.lock().await;
        self.check_instance(port).await?;
        if !self.is_target_strictly_owned_by(safe_id, owner_id) {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：无权关闭未归属当前会话的浏览器标签".into(),
            ));
        }
        let close_res = cdp_close_tab(port, safe_id).await;
        if close_res.is_err() {
            // 若浏览器进程恰好已随最后标签退出，直接清理流与账本而非误报关页失败。
            if self.cleanup_if_browser_exited(&mut guard, port).await {
                drop(guard);
                self.notify_targets_changed(None);
                return Ok(());
            }
            close_res?;
        }
        let outcome = self
            .confirm_tabs_closed(&mut guard, port, &[safe_id.to_owned()])
            .await;
        if outcome.browser_gone {
            drop(guard);
            self.notify_targets_changed(None);
            return Ok(());
        }
        if !outcome.closed_ids.iter().any(|id| id == safe_id) {
            return Err(WorkspaceError::Io(
                "标签页未能关闭，请确认页面弹窗后重试".into(),
            ));
        }
        crate::util::lock_unpoisoned(&self.quota).remove_tab(safe_id);
        self.detach_target_streams(safe_id).await;
        self.notify_targets_changed_for_owner(owner_id, None);
        if outcome.remaining_empty {
            self.arm_zero_tab_timer();
        }
        Ok(())
    }

    async fn cleanup_if_browser_exited(
        &self,
        guard: &mut Option<ManagedBrowser>,
        port: u16,
    ) -> bool {
        let proc_exited = guard
            .as_mut()
            .is_some_and(|b| b.port == port && !b.is_running());
        let endpoint_gone = proc_exited || !probe_cdp_port(port).await;
        if !proc_exited && !endpoint_gone {
            return false;
        }
        if proc_exited {
            guard.take();
            self.clear_all_streams().await;
            let _ = self.monitor.lock().await.take();
            self.reset_browser_meta();
            return true;
        }
        false
    }

    async fn confirm_tabs_closed(
        &self,
        guard: &mut Option<ManagedBrowser>,
        port: u16,
        requested: &[String],
    ) -> TabsCloseOutcome {
        let mut outcome = TabsCloseOutcome::default();
        if requested.is_empty() {
            outcome.all_closed = true;
            return outcome;
        }
        // Chrome `/json/close` 会先返回 "Target is closing" 再异步销毁页面；
        // 核实目标真正从 `/json/list` 消失再清理账本，若浏览器随最后标签自动退出则立即全量收尾。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(600);
        loop {
            match cdp_list_targets(port).await {
                Ok(live) => {
                    outcome.closed_ids = requested
                        .iter()
                        .filter(|id| !live.iter().any(|t| t.id == **id))
                        .cloned()
                        .collect();
                    outcome.all_closed = outcome.closed_ids.len() == requested.len();
                    if outcome.all_closed || tokio::time::Instant::now() >= deadline {
                        let mut quota = crate::util::lock_unpoisoned(&self.quota);
                        for id in &outcome.closed_ids {
                            quota.remove_tab(id);
                        }
                        outcome.remaining_empty = !quota.has_real_tabs(&live);
                        break;
                    }
                }
                Err(err) => {
                    if self.cleanup_if_browser_exited(guard, port).await {
                        outcome.browser_gone = true;
                        outcome.all_closed = true;
                        outcome.remaining_empty = true;
                        outcome.closed_ids = requested.to_vec();
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        tracing::warn!(port, "关页后核实剩余标签失败: {err}");
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        outcome
    }

    async fn close_and_confirm_tabs(
        &self,
        guard: &mut Option<ManagedBrowser>,
        port: u16,
        target_ids: &[String],
    ) -> TabsCloseOutcome {
        let mut sent = Vec::with_capacity(target_ids.len());
        for tid in target_ids {
            if cdp_close_tab(port, tid).await.is_ok() {
                sent.push(tid.clone());
            } else if self.cleanup_if_browser_exited(guard, port).await {
                return TabsCloseOutcome {
                    closed_ids: target_ids.to_vec(),
                    all_closed: true,
                    remaining_empty: true,
                    browser_gone: true,
                };
            }
        }
        let mut outcome = self.confirm_tabs_closed(guard, port, &sent).await;
        outcome.all_closed = outcome.all_closed && sent.len() == target_ids.len();
        outcome
    }

    /// 会话归档时关闭其持有的全部真实标签页并回收推流（独立任务执行，确认关闭后再清理账本与隔离上下文）。
    pub async fn detach_for_session(&self, session_id: &str) {
        let mgr = self.clone();
        let sid = session_id.to_owned();
        run_cancel_safe_unit(async move { mgr.detach_for_session_inner(&sid).await }).await;
    }

    async fn detach_for_session_inner(&self, session_id: &str) {
        self.detach_streams_for_session(session_id).await;
        let mut guard = self.browser.lock().await;
        let (owned_tabs, owned_contexts) = {
            let quota = crate::util::lock_unpoisoned(&self.quota);
            (
                quota.session_tab_ids(session_id),
                quota.session_context_ids(session_id),
            )
        };
        let Some(port) = guard.as_ref().map(|b| b.port) else {
            let _ = crate::util::lock_unpoisoned(&self.quota).take_session_tabs(session_id);
            return;
        };
        let outcome = self
            .close_and_confirm_tabs(&mut guard, port, &owned_tabs)
            .await;
        if outcome.browser_gone {
            drop(guard);
            self.notify_targets_changed(None);
            return;
        }
        if outcome.all_closed && !owned_contexts.is_empty() {
            let disposed = cdp_dispose_browser_contexts(port, &owned_contexts).await;
            let mut quota = crate::util::lock_unpoisoned(&self.quota);
            for ctx_id in disposed {
                quota.remove_browser_context(&ctx_id);
            }
        }
        if outcome.remaining_empty {
            self.arm_zero_tab_timer();
        }
    }

    /// AI 经 CDP 代理创建新页面后登记归属（不覆写已归属其他会话的标签）、定向通知该会话，并在后台静默清理残留的冷启动空白占位页。
    pub(in crate::workspace) fn record_ai_tab_owner(
        &self,
        target_id: &str,
        owner_id: &str,
    ) -> bool {
        let (owned, has_boot_blanks) = {
            let mut quota = crate::util::lock_unpoisoned(&self.quota);
            let owned = quota.record_tab_if_unowned(target_id, owner_id, now_millis());
            (owned, quota.has_unowned_boot_blanks())
        };
        if !owned {
            tracing::warn!(target_id, owner_id, "拒绝覆写已归属其他会话的标签页");
            return false;
        }
        self.zero_tab_since_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.touch_activity();
        self.notify_targets_changed_for_owner(owner_id, Some(target_id.to_owned()));
        if has_boot_blanks && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let mgr = self.clone();
            let keep_id = target_id.to_owned();
            handle.spawn(async move {
                mgr.reap_boot_blanks(&keep_id).await;
            });
        }
        true
    }

    pub(super) async fn reserve_ai_tab_quota_inner(&self, owner: &str) {
        let _guard = self.browser.lock().await;
        let port = self.last_port.load(Ordering::Relaxed);
        if port == 0 {
            crate::util::lock_unpoisoned(&self.quota).reserve_pending_ai_create(owner);
            return;
        }
        let live = cdp_list_targets(port).await.ok();
        let protected = self.protected_target_ids().await;
        let evict_ids = {
            let mut quota = crate::util::lock_unpoisoned(&self.quota);
            let incoming = quota.reserve_pending_ai_create(owner);
            live.as_deref().map_or_else(Vec::new, |list| {
                quota.prune_missing(list);
                quota.eviction_candidates_for_add(owner, list, &protected, incoming)
            })
        };
        self.evict_tabs(port, evict_ids).await;
    }

    pub(in crate::workspace) fn release_ai_tab_reservation(&self, owner_session_id: &str) {
        crate::util::lock_unpoisoned(&self.quota).release_pending_ai_create(owner_session_id);
    }

    pub(in crate::workspace) fn can_create_browser_context(&self, pending: usize) -> bool {
        crate::util::lock_unpoisoned(&self.quota)
            .total_browser_contexts()
            .saturating_add(pending)
            < crate::workspace::web_control::MAX_TRACKED_BROWSER_CONTEXTS
    }

    pub(in crate::workspace) fn notify_agent_pointer(
        &self,
        owner_id: &str,
        target_id: &str,
        x: i32,
        y: i32,
        action: WebPointerAction,
    ) {
        self.emit_event(
            Some(owner_id.to_owned()),
            Event::WebAgentPointer {
                tab_id: String::new(),
                target_id: target_id.to_owned(),
                x,
                y,
                action,
            },
        );
    }

    /// 提取已附着 CDP 页面的当前选中文本（供快捷键复制与剪切）。
    pub async fn cdp_extract_selection_owned(
        &self,
        conn_id: Uuid,
        tab_id: &str,
    ) -> Result<String, WorkspaceError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cdp_control(
            conn_id,
            tab_id,
            None,
            CdpControl::ExtractSelection { reply: reply_tx },
        )
        .await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| WorkspaceError::Io("提取页面选中文本超时".into()))?
            .map_err(|_| WorkspaceError::Io("CDP 实况流已断开".into()))?
    }
}
