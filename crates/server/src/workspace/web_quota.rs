//! 会话级标签复用、隔离上下文归属与 LRU 配额回收器（彻底杜绝新标签页无限堆积，并精确隔离冷启动空白占位页）。

use std::collections::{HashMap, HashSet};

use mesh_protocol::CdpTargetInfo;

/// 单个会话默认允许保留的最大标签数量。
pub const MAX_TABS_PER_SESSION: usize = 8;
/// 整台 Hub 默认允许保留的最大托管浏览器标签数量。
pub const MAX_TABS_GLOBAL: usize = 32;
/// 最多追踪的隔离 `browserContextId` 归属条目上限。
pub const MAX_TRACKED_BROWSER_CONTEXTS: usize = 256;

/// 判断 URL 是否为空白可复用新标签。
pub fn is_blank_tab_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty()
        || trimmed == "about:blank"
        || trimmed.starts_with("chrome://newtab")
        || trimmed.starts_with("edge://newtab")
}

#[derive(Debug, Clone)]
struct TabMeta {
    owner_session_id: String,
    last_used_ms: u64,
}

/// 会话级标签复用、隔离上下文归属与 LRU 配额回收器。
#[derive(Debug, Default)]
pub struct SessionTabQuota {
    tabs: HashMap<String, TabMeta>,
    /// Chrome 冷启动自带、尚未被任何会话认领的初始 `about:blank` 占位页 ID。
    boot_blanks: HashSet<String>,
    /// `browserContextId -> owner_session_id` 归属账本，防止跨会话读写或销毁隔离上下文。
    browser_contexts: HashMap<String, String>,
    /// 并发在途尚未收到响应的 AI `Target.createTarget` 预占计数（按根会话记账）。
    pending_ai_creates: HashMap<String, usize>,
}

impl SessionTabQuota {
    pub fn record_tab(&mut self, target_id: &str, owner_session_id: &str, now_ms: u64) {
        self.boot_blanks.remove(target_id);
        self.tabs.insert(
            target_id.to_owned(),
            TabMeta {
                owner_session_id: owner_session_id.to_owned(),
                last_used_ms: now_ms,
            },
        );
    }

    /// 仅在目标无归属或已归属同一会话时登记，严禁静默夺取他会话已有标签页归属。
    pub fn record_tab_if_unowned(
        &mut self,
        target_id: &str,
        owner_session_id: &str,
        now_ms: u64,
    ) -> bool {
        if let Some(existing) = self.owner_of(target_id)
            && !existing.is_empty()
            && existing != owner_session_id
        {
            return false;
        }
        self.record_tab(target_id, owner_session_id, now_ms);
        true
    }

    pub fn reserve_pending_ai_create(&mut self, owner_session_id: &str) -> usize {
        let entry = self
            .pending_ai_creates
            .entry(owner_session_id.to_owned())
            .or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn release_pending_ai_create(&mut self, owner_session_id: &str) {
        if let Some(count) = self.pending_ai_creates.get_mut(owner_session_id) {
            if *count <= 1 {
                self.pending_ai_creates.remove(owner_session_id);
            } else {
                *count -= 1;
            }
        }
    }

    pub fn total_browser_contexts(&self) -> usize {
        self.browser_contexts.len()
    }

    /// 标记新拉起 Chrome 实例初始自带的无归属空白占位页（绝不向会话暴露，仅按需认领或随首张真页创建后静默回收）。
    pub fn mark_boot_blanks(&mut self, live_targets: &[CdpTargetInfo]) {
        for t in live_targets {
            if is_blank_tab_url(&t.url) {
                self.mark_boot_blank_id(&t.id);
            }
        }
    }

    pub fn mark_boot_blank_id(&mut self, target_id: &str) {
        if !target_id.is_empty() && self.owner_of(target_id).is_none_or(str::is_empty) {
            self.boot_blanks.insert(target_id.to_owned());
        }
    }

    pub fn is_unowned_boot_blank(&self, target_id: &str) -> bool {
        self.boot_blanks.contains(target_id) && self.owner_of(target_id).is_none_or(str::is_empty)
    }

    pub fn has_unowned_boot_blanks(&self) -> bool {
        self.boot_blanks
            .iter()
            .any(|id| self.owner_of(id).is_none_or(str::is_empty))
    }

    /// 判断存活页面中是否还存在真实标签（过滤掉未认领的冷启动空白占位页，确保零真页时正常触发自动退出）。
    pub fn has_real_tabs(&self, live_targets: &[CdpTargetInfo]) -> bool {
        live_targets
            .iter()
            .any(|t| !self.is_unowned_boot_blank(&t.id))
    }

    /// 收集可静默回收的残留冷启动空白占位页（排除刚创建的新页与活跃附着流，绝不误伤并发在途的 `Target.createTarget`）。
    pub fn unowned_boot_blank_ids(
        &self,
        live_targets: &[CdpTargetInfo],
        exclude_id: &str,
        protected: &HashSet<String>,
    ) -> Vec<String> {
        let max_close = live_targets.len().saturating_sub(1);
        live_targets
            .iter()
            .filter(|t| {
                t.id != exclude_id
                    && !protected.contains(&t.id)
                    && is_blank_tab_url(&t.url)
                    && self.is_unowned_boot_blank(&t.id)
            })
            .take(max_close)
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn touch_tab(&mut self, target_id: &str, now_ms: u64) {
        if let Some(meta) = self.tabs.get_mut(target_id) {
            meta.last_used_ms = now_ms;
        }
    }

    /// 摘除标签记录并返回其非空归属根会话 ID。
    pub fn remove_tab_returning_owner(&mut self, target_id: &str) -> Option<String> {
        self.boot_blanks.remove(target_id);
        self.tabs
            .remove(target_id)
            .map(|m| m.owner_session_id)
            .filter(|owner| !owner.is_empty())
    }

    pub fn remove_tab(&mut self, target_id: &str) {
        let _ = self.remove_tab_returning_owner(target_id);
    }

    /// 列出指定根会话当前持有的全部标签 ID（不修改账本，供真实关页确认后再清理）。
    pub fn session_tab_ids(&self, owner_session_id: &str) -> Vec<String> {
        if owner_session_id.is_empty() {
            return Vec::new();
        }
        self.tabs
            .iter()
            .filter(|(_, meta)| meta.owner_session_id == owner_session_id)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 取出并删除指定根会话持有的全部标签 ID（用于浏览器未运行或测试清理场景）。
    pub fn take_session_tabs(&mut self, owner_session_id: &str) -> Vec<String> {
        let ids = self.session_tab_ids(owner_session_id);
        for id in &ids {
            self.tabs.remove(id);
            self.boot_blanks.remove(id);
        }
        self.remove_session_contexts(owner_session_id);
        ids
    }

    pub fn record_browser_context(&mut self, context_id: &str, owner_session_id: &str) {
        if context_id.is_empty() || owner_session_id.is_empty() {
            return;
        }
        if self.browser_contexts.len() >= MAX_TRACKED_BROWSER_CONTEXTS
            && !self.browser_contexts.contains_key(context_id)
        {
            // Chrome 侧已创建成功时绝不静默丢弃归属记录（否则会导致新建上下文永久自锁），仅告警提示上层尽快清理。
            tracing::warn!(
                count = self.browser_contexts.len(),
                limit = MAX_TRACKED_BROWSER_CONTEXTS,
                "隔离 BrowserContext 归属记录超出软上限，仍登记以避免上下文自锁"
            );
        }
        self.browser_contexts
            .insert(context_id.to_owned(), owner_session_id.to_owned());
    }

    /// 列出指定根会话当前持有的全部 `browserContextId`（不修改账本，供真实销毁确认后再清理）。
    pub fn session_context_ids(&self, owner_session_id: &str) -> Vec<String> {
        if owner_session_id.is_empty() {
            return Vec::new();
        }
        self.browser_contexts
            .iter()
            .filter(|(_, owner)| owner.as_str() == owner_session_id)
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn is_browser_context_owned_by(&self, context_id: &str, owner_session_id: &str) -> bool {
        !context_id.is_empty()
            && !owner_session_id.is_empty()
            && self
                .browser_contexts
                .get(context_id)
                .is_some_and(|owner| owner == owner_session_id)
    }

    pub fn remove_browser_context(&mut self, context_id: &str) {
        self.browser_contexts.remove(context_id);
    }

    pub fn remove_session_contexts(&mut self, owner_session_id: &str) {
        if !owner_session_id.is_empty() {
            self.browser_contexts
                .retain(|_, owner| owner != owner_session_id);
        }
    }

    /// 会话归档时清理该会话在配额账本中的所有登记记录。
    #[cfg(test)]
    pub fn remove_session(&mut self, owner_session_id: &str) {
        let _ = self.take_session_tabs(owner_session_id);
    }

    /// 浏览器退出或重置时清空全部配额账本、隔离上下文归属与冷启动占位标记。
    pub fn clear(&mut self) {
        self.tabs.clear();
        self.boot_blanks.clear();
        self.browser_contexts.clear();
    }

    pub fn owner_of(&self, target_id: &str) -> Option<&str> {
        self.tabs
            .get(target_id)
            .map(|m| m.owner_session_id.as_str())
    }

    /// 若 `opener_id` 已有明确归属且 `target_id` 尚未归属其他会话，则继承登记归属（用于 `window.open`/`target="_blank"`）。
    pub fn try_inherit_owner(
        &mut self,
        target_id: &str,
        opener_id: &str,
        now_ms: u64,
    ) -> Option<String> {
        if target_id.is_empty() || opener_id.is_empty() {
            return None;
        }
        let opener_owner = self
            .owner_of(opener_id)
            .filter(|owner| !owner.is_empty())?
            .to_owned();
        match self.owner_of(target_id) {
            Some(existing) if !existing.is_empty() => Some(existing.to_owned()),
            _ => {
                self.record_tab(target_id, &opener_owner, now_ms);
                Some(opener_owner)
            }
        }
    }

    /// 若 `context_id` 已有明确归属且 `target_id` 尚未归属其他会话，则按隔离上下文继承归属（用于 `noopener` 弹窗）。
    pub fn try_inherit_owner_by_context(
        &mut self,
        target_id: &str,
        context_id: &str,
        now_ms: u64,
    ) -> Option<String> {
        if target_id.is_empty() || context_id.is_empty() {
            return None;
        }
        let ctx_owner = self
            .browser_contexts
            .get(context_id)
            .filter(|owner| !owner.is_empty())?
            .clone();
        match self.owner_of(target_id) {
            Some(existing) if !existing.is_empty() => Some(existing.to_owned()),
            _ => {
                self.record_tab(target_id, &ctx_owner, now_ms);
                Some(ctx_owner)
            }
        }
    }

    /// 检查除 `owner_session_id` 外是否还有其他会话持有受管标签页。
    pub fn has_other_owner_tabs(&self, owner_session_id: &str) -> bool {
        self.tabs
            .values()
            .any(|m| !m.owner_session_id.is_empty() && m.owner_session_id != owner_session_id)
    }

    pub fn prune_missing(&mut self, live_targets: &[CdpTargetInfo]) {
        let live: HashSet<&str> = live_targets.iter().map(|t| t.id.as_str()).collect();
        self.tabs.retain(|id, _| live.contains(id.as_str()));
        self.boot_blanks.retain(|id| live.contains(id.as_str()));
    }

    /// 查找同会话可复用的空闲空白标签：优先复用本会话已有空白页，其次认领已知冷启动空白占位页，
    /// 绝不误抢其他会话并发在途的 `Target.createTarget` 或健康探活页。
    pub fn find_reusable_blank(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
    ) -> Option<CdpTargetInfo> {
        if !owner_session_id.is_empty()
            && let Some(own) = live_targets.iter().find(|t| {
                is_blank_tab_url(&t.url) && self.owner_of(&t.id) == Some(owner_session_id)
            })
        {
            return Some(own.clone());
        }
        live_targets
            .iter()
            .find(|t| is_blank_tab_url(&t.url) && self.is_unowned_boot_blank(&t.id))
            .cloned()
    }

    /// 打开新标签前检查配额：若可复用空白页则立即登记/刷新归属并返回；否则按 `(len + 1) - MAX` 计算待回收最久未用空闲标签。
    /// 调用方须在 `cdp_close_tab` 成功后调用 `remove_tab`，避免关页失败导致账本提前丢失。
    pub(crate) fn cdp_new_tab_quota_prepare(
        &mut self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        active_target_ids: &HashSet<String>,
        url_is_none: bool,
        now_ms: u64,
    ) -> (Option<CdpTargetInfo>, Vec<String>) {
        self.prune_missing(live_targets);
        if url_is_none
            && let Some(reused) = self.find_reusable_blank(owner_session_id, live_targets)
        {
            if !owner_session_id.is_empty() {
                self.record_tab(&reused.id, owner_session_id, now_ms);
            } else {
                self.touch_tab(&reused.id, now_ms);
            }
            return (Some(reused), Vec::new());
        }
        let evict_ids =
            self.eviction_candidates_for_add(owner_session_id, live_targets, active_target_ids, 1);
        (None, evict_ids)
    }

    pub fn eviction_candidates_for_add(
        &self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        active_target_ids: &HashSet<String>,
        incoming: usize,
    ) -> Vec<String> {
        let session_tabs: Vec<&CdpTargetInfo> = live_targets
            .iter()
            .filter(|t| {
                self.tabs
                    .get(&t.id)
                    .is_some_and(|m| m.owner_session_id == owner_session_id)
            })
            .collect();
        let mut to_evict = Vec::new();
        let session_over = session_tabs
            .len()
            .saturating_add(incoming)
            .saturating_sub(MAX_TABS_PER_SESSION);
        if session_over > 0 {
            let mut candidates: Vec<(&str, u64)> = session_tabs
                .iter()
                .filter(|t| !active_target_ids.contains(&t.id))
                .map(|t| {
                    let ts = self.tabs.get(&t.id).map_or(0, |m| m.last_used_ms);
                    (t.id.as_str(), ts)
                })
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);
            for (id, _) in candidates.into_iter().take(session_over) {
                to_evict.push(id.to_owned());
            }
        }
        let remaining_global = live_targets.len().saturating_sub(to_evict.len());
        let global_over = remaining_global
            .saturating_add(incoming)
            .saturating_sub(MAX_TABS_GLOBAL);
        if global_over > 0 {
            // 仅驱逐未认领冷启动占位页（最优先）及已登记归属的旧页（按真实 LRU），
            // 严禁把并发在途尚未入账的新页按 `ts = 0` 当作最旧页误杀。
            let mut candidates: Vec<(&str, u8, u64)> = live_targets
                .iter()
                .filter(|t| {
                    !active_target_ids.contains(&t.id) && !to_evict.iter().any(|e| e == &t.id)
                })
                .filter_map(|t| {
                    if self.is_unowned_boot_blank(&t.id) {
                        Some((t.id.as_str(), 0, 0))
                    } else {
                        self.tabs
                            .get(&t.id)
                            .map(|m| (t.id.as_str(), 1, m.last_used_ms))
                    }
                })
                .collect();
            candidates.sort_by_key(|&(_, tier, ts)| (tier, ts));
            for (id, _, _) in candidates.into_iter().take(global_over) {
                to_evict.push(id.to_owned());
            }
        }
        to_evict
    }
}

#[cfg(test)]
mod bug_tests {
    use super::*;

    #[test]
    fn records_257th_browser_context_instead_of_dropping() {
        let mut quota = SessionTabQuota::default();
        for i in 0..=MAX_TRACKED_BROWSER_CONTEXTS {
            quota.record_browser_context(&format!("ctx-{i}"), "sess-a");
        }
        let last = format!("ctx-{MAX_TRACKED_BROWSER_CONTEXTS}");
        assert!(quota.is_browser_context_owned_by(&last, "sess-a"));
        assert_eq!(
            quota.session_context_ids("sess-a").len(),
            MAX_TRACKED_BROWSER_CONTEXTS + 1
        );
    }
}
