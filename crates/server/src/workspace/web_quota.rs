//! 会话级标签归属、隔离上下文归属与 LRU 配额回收账本。

use std::collections::{HashMap, HashSet};

use crate::workspace::web_http::CdpTargetInfo;

/// 单个会话默认允许保留的最大标签数量。
pub const MAX_TABS_PER_SESSION: usize = 8;
/// 整台 Hub 默认允许保留的最大托管浏览器标签数量。
pub const MAX_TABS_GLOBAL: usize = 32;
/// 最多追踪的隔离 `browserContextId` 归属条目上限。
pub const MAX_TRACKED_BROWSER_CONTEXTS: usize = 256;

#[derive(Debug, Clone)]
struct TabMeta {
    owner_session_id: String,
    last_used_ms: u64,
}

/// 会话级标签归属、隔离上下文归属与 LRU 配额回收器。
#[derive(Debug, Default)]
pub struct SessionTabQuota {
    tabs: HashMap<String, TabMeta>,
    /// `browserContextId -> owner_session_id` 归属账本，防止跨会话读写或销毁隔离上下文。
    browser_contexts: HashMap<String, String>,
    /// 并发在途尚未收到响应的 AI `Target.createTarget` 预占计数（按根会话记账）。
    pending_ai_creates: HashMap<String, usize>,
}

impl SessionTabQuota {
    pub fn record_tab(&mut self, target_id: &str, owner_session_id: &str, now_ms: u64) {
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

    pub fn clear_pending_ai_create(&mut self, owner_session_id: &str) {
        self.pending_ai_creates.remove(owner_session_id);
    }

    pub fn total_browser_contexts(&self) -> usize {
        self.browser_contexts.len()
    }

    pub fn remove_tab(&mut self, target_id: &str) {
        self.tabs.remove(target_id);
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

    /// 取出并删除指定根会话持有的全部标签 ID 与隔离上下文归属记录。
    pub fn take_session_tabs(&mut self, owner_session_id: &str) -> Vec<String> {
        let ids = self.session_tab_ids(owner_session_id);
        for id in &ids {
            self.tabs.remove(id);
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
            // 上游已创建成功时绝不静默丢弃归属记录（避免上下文永久自锁），仅告警提示上层尽快清理。
            tracing::warn!(
                count = self.browser_contexts.len(),
                limit = MAX_TRACKED_BROWSER_CONTEXTS,
                "隔离 BrowserContext 归属记录超出软上限，仍登记以避免上下文自锁"
            );
        }
        self.browser_contexts
            .insert(context_id.to_owned(), owner_session_id.to_owned());
    }

    #[cfg(test)]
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

    /// 浏览器退出或注册重置时清空全部归属与上下文账本。
    pub fn clear(&mut self) {
        self.tabs.clear();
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

    pub fn prune_missing(&mut self, live_targets: &[CdpTargetInfo]) {
        let live: HashSet<&str> = live_targets.iter().map(|t| t.id.as_str()).collect();
        self.tabs.retain(|id, _| live.contains(id.as_str()));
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
            // 仅驱逐已登记归属的旧页（按真实 LRU），严禁误杀并发在途尚未入账的新页。
            let mut candidates: Vec<(&str, u64)> = live_targets
                .iter()
                .filter(|t| {
                    !active_target_ids.contains(&t.id) && !to_evict.iter().any(|e| e == &t.id)
                })
                .filter_map(|t| {
                    self.tabs
                        .get(&t.id)
                        .map(|m| (t.id.as_str(), m.last_used_ms))
                })
                .collect();
            candidates.sort_by_key(|&(_, ts)| ts);
            for (id, _) in candidates.into_iter().take(global_over) {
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
