//! `WebPreviewManager` 的归属隔离、AI 光标与选中文本提取扩展方法。

use std::path::Path;

use mesh_protocol::{CdpTargetInfo, Event, WebBrowserInfo, WebPointerAction};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{WebPreviewManager, now_millis};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::cdp_close_tab;
use crate::workspace::web_http::{cdp_list_targets, validate_target_id};
use crate::workspace::web_stream::CdpControl;

impl WebPreviewManager {
    pub(in crate::workspace) fn data_dir(&self) -> &Path {
        &self.data_dir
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

    /// 若 `opener_id` 归属 `owner_id` 且 `target_id` 尚未归属其他会话，则继承登记归属（用于弹窗/`window.open`）。
    pub(in crate::workspace) fn try_inherit_tab_owner(
        &self,
        target_id: &str,
        opener_id: &str,
        owner_id: &str,
    ) -> bool {
        if target_id.is_empty() || opener_id.is_empty() || owner_id.is_empty() {
            return false;
        }
        let mut quota = crate::util::lock_unpoisoned(&self.quota);
        if quota.owner_of(opener_id) != Some(owner_id) {
            return false;
        }
        match quota.owner_of(target_id) {
            Some(existing) if existing == owner_id => true,
            Some(existing) if !existing.is_empty() => false,
            _ => {
                quota.record_tab(target_id, owner_id, now_millis());
                true
            }
        }
    }

    /// 核实标签归属权：若已明确归属其他会话则拒绝；无归属的初创空白页允许当前会话认领。
    pub(super) fn verify_or_claim_target_owner(
        &self,
        target_id: &str,
        owner_id: &str,
    ) -> Result<(), WorkspaceError> {
        if owner_id.is_empty() {
            return Err(WorkspaceError::InvalidPath("缺少关联会话".into()));
        }
        let mut quota = crate::util::lock_unpoisoned(&self.quota);
        match quota.owner_of(target_id) {
            Some(existing) if !existing.is_empty() && existing != owner_id => Err(
                WorkspaceError::InvalidPath("安全限制：无权操作其他会话的浏览器标签".into()),
            ),
            Some(existing) if existing == owner_id => Ok(()),
            _ => {
                quota.record_tab(target_id, owner_id, now_millis());
                Ok(())
            }
        }
    }

    /// 校验目标标签未归属其他会话（不修改账本，用于只读列表过滤与关闭/聚焦预检）。
    pub(super) fn is_target_accessible_by(&self, target_id: &str, owner_id: &str) -> bool {
        if owner_id.is_empty() {
            return false;
        }
        let quota = crate::util::lock_unpoisoned(&self.quota);
        match quota.owner_of(target_id) {
            Some(existing) if !existing.is_empty() => existing == owner_id,
            _ => true,
        }
    }

    fn is_target_unowned(&self, target_id: &str) -> bool {
        crate::util::lock_unpoisoned(&self.quota)
            .owner_of(target_id)
            .is_none_or(str::is_empty)
    }

    /// 按可选会话归属过滤托管浏览器只读状态：传入 `owner_id` 时过滤他会话私有标签；未传时仅返回未认领标签。
    pub async fn browser_status_for_owner(
        &self,
        owner_id: Option<&str>,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut info = self.browser_status().await?;
        match owner_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(owner) => info
                .targets
                .retain(|t| self.is_target_accessible_by(&t.id, owner)),
            None => info.targets.retain(|t| self.is_target_unowned(&t.id)),
        }
        Ok(info)
    }

    /// 按需拉起或复用托管浏览器，并仅返回当前 `owner_id` 可访问的存活页面。
    pub async fn ensure_browser_for_owner(
        &self,
        owner_id: &str,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut info = self.ensure_browser().await?;
        info.targets
            .retain(|t| self.is_target_accessible_by(&t.id, owner_id));
        Ok(info)
    }

    /// 会话侧请求关闭托管浏览器：存在其他会话存活标签时拒绝，防止跨会话误杀。
    pub async fn close_browser_for_owner(&self, owner_id: &str) -> Result<(), WorkspaceError> {
        if owner_id.is_empty() {
            return Err(WorkspaceError::InvalidPath("缺少关联会话".into()));
        }
        let managed = {
            let mut guard = self.browser.lock().await;
            if let Some(browser) = guard.as_ref() {
                let live_opt = cdp_list_targets(browser.port).await.ok();
                let mut quota = crate::util::lock_unpoisoned(&self.quota);
                if let Some(live) = live_opt {
                    quota.prune_missing(&live);
                }
                // cdp_list_targets 瞬时失败且浏览器仍在运行时，按未裁剪的账本保守拒关。
                if quota.has_other_owner_tabs(owner_id) {
                    return Err(WorkspaceError::InvalidPath(
                        "安全限制：其他活跃会话仍持有打开的网页标签，禁止关闭共享浏览器".into(),
                    ));
                }
            }
            self.take_managed_for_shutdown(&mut guard).await
        };
        self.clear_all_streams().await;
        if let Some(mut b) = managed {
            b.shutdown().await;
        }
        self.notify_targets_changed(None);
        Ok(())
    }

    /// 列出指定根会话可访问的存活标签页（过滤掉明确归属其他会话的标签）。
    pub async fn cdp_targets_for_owner(
        &self,
        port: u16,
        owner_id: &str,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let live = self.cdp_targets(port).await?;
        Ok(live
            .into_iter()
            .filter(|t| self.is_target_accessible_by(&t.id, owner_id))
            .collect())
    }

    /// 关闭指定根会话可访问的标签页（仅在 HTTP 关页成功后摘除实况流与账本）。
    pub async fn cdp_close_tab_for_owner(
        &self,
        port: u16,
        target_id: &str,
        owner_id: &str,
    ) -> Result<(), WorkspaceError> {
        let safe_id = validate_target_id(target_id)?;
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        if !self.is_target_accessible_by(safe_id, owner_id) {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：无权关闭其他会话的浏览器标签".into(),
            ));
        }
        cdp_close_tab(port, safe_id).await?;
        self.detach_target_streams(safe_id).await;
        crate::util::lock_unpoisoned(&self.quota).remove_tab(safe_id);
        // Chrome `/json/close` 会先返回 "Target is closing" 再异步销毁页面；
        // 短暂等到目标真正从 `/json/list` 消失再广播，避免前端立刻拉列表把刚关的标签复活。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(600);
        let mut remaining_empty = false;
        loop {
            match cdp_list_targets(port).await {
                Ok(live) => {
                    if !live.iter().any(|t| t.id == safe_id) {
                        remaining_empty = live.is_empty();
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(port, target_id = %safe_id, "关页后核实剩余标签失败: {err}");
                    break;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        self.notify_targets_changed(None);
        if remaining_empty {
            self.arm_zero_tab_timer();
        }
        Ok(())
    }

    /// AI 经 CDP 代理创建新页面后登记归属与最近使用时间。
    pub(in crate::workspace) fn record_ai_tab_owner(&self, target_id: &str, owner_id: &str) {
        crate::util::lock_unpoisoned(&self.quota).record_tab(target_id, owner_id, now_millis());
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
