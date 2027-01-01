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
    reg_seq: u64,
}

/// 预占双维度代际号：同时隔离全局 `clear()` 与按 `owner_id` 的 `clear_pending_ai_create`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservationGen {
    pub global: u64,
    pub owner: u64,
}

/// 会话级标签归属、隔离上下文归属与 LRU 配额回收器。
#[derive(Debug, Default)]
pub struct SessionTabQuota {
    tabs: HashMap<String, TabMeta>,
    /// `browserContextId -> owner_session_id` 归属账本，防止跨会话读写或销毁隔离上下文。
    browser_contexts: HashMap<String, String>,
    /// 并发在途尚未收到响应的 AI `Target.createTarget` 预占计数（按根会话记账）。
    pending_ai_creates: HashMap<String, usize>,
    /// 跨连接全局在途尚未收到响应的 `Target.createBrowserContext` 预占计数。
    pending_browser_contexts: usize,
    /// 全局代际号：每次 `clear()` 递增，旧代际释放在新代际中一律忽略。
    generation: u64,
    /// 按根会话维度的预占代际号：每次 `clear_pending_ai_create(owner_id)` 递增，防止归档+取消归档跨代际误扣。
    owner_generations: HashMap<String, u64>,
    /// 单调递增标签登记序号，用于 `prune_missing_before` 免疫并发建标签 TOCTOU 误清。
    reg_seq: u64,
}

impl SessionTabQuota {
    pub fn current_reg_seq(&self) -> u64 {
        self.reg_seq
    }

    pub fn record_tab(&mut self, target_id: &str, owner_session_id: &str, now_ms: u64) {
        self.reg_seq = self.reg_seq.wrapping_add(1);
        let seq = self.reg_seq;
        self.tabs.insert(
            target_id.to_owned(),
            TabMeta {
                owner_session_id: owner_session_id.to_owned(),
                last_used_ms: now_ms,
                reg_seq: seq,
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

    pub fn pending_ai_create_count(&self, owner_session_id: &str) -> usize {
        self.pending_ai_creates
            .get(owner_session_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn total_pending_ai_creates(&self) -> usize {
        self.pending_ai_creates
            .values()
            .copied()
            .fold(0usize, usize::saturating_add)
    }

    pub fn reserve_pending_ai_create(&mut self, owner_session_id: &str) -> usize {
        let entry = self
            .pending_ai_creates
            .entry(owner_session_id.to_owned())
            .or_insert(0);
        *entry += 1;
        *entry
    }

    fn owner_gen(&self, owner_session_id: &str) -> u64 {
        self.owner_generations
            .get(owner_session_id)
            .copied()
            .unwrap_or(0)
    }

    fn current_reservation_gen(&self, owner_session_id: &str) -> ReservationGen {
        ReservationGen {
            global: self.generation,
            owner: self.owner_gen(owner_session_id),
        }
    }

    /// 校验将本次在途建页计入 8/32 配额后是否允许预占（返回双维度代际号）。
    pub fn try_reserve_pending_ai_create(
        &mut self,
        owner_session_id: &str,
        live_targets: &[CdpTargetInfo],
        planned_evictions: &[String],
        incoming: usize,
    ) -> Result<ReservationGen, &'static str> {
        let evict_set: HashSet<&str> = planned_evictions.iter().map(String::as_str).collect();
        let remaining_session = live_targets
            .iter()
            .filter(|t| {
                !evict_set.contains(t.id.as_str())
                    && self
                        .tabs
                        .get(&t.id)
                        .is_some_and(|m| m.owner_session_id == owner_session_id)
            })
            .count();
        let remaining_global = live_targets
            .iter()
            .filter(|t| !evict_set.contains(t.id.as_str()))
            .count();
        let session_projected = remaining_session
            .saturating_add(self.pending_ai_create_count(owner_session_id))
            .saturating_add(incoming);
        if session_projected > MAX_TABS_PER_SESSION {
            return Err("当前会话并发创建标签页达到上限，请等待现有创建完成");
        }
        let global_projected = remaining_global
            .saturating_add(self.total_pending_ai_creates())
            .saturating_add(incoming);
        if global_projected > MAX_TABS_GLOBAL {
            return Err("全局浏览器标签页并发创建达到上限，请稍后重试");
        }
        self.reserve_pending_ai_create(owner_session_id);
        Ok(self.current_reservation_gen(owner_session_id))
    }

    /// 上游目标列表暂不可用时，仍按本地账本与 `pending_ai_creates` 强制守住 8/32 配额上限。
    pub fn try_reserve_pending_ai_create_offline(
        &mut self,
        owner_session_id: &str,
        incoming: usize,
    ) -> Result<ReservationGen, &'static str> {
        let session_tabs = self.session_tab_ids(owner_session_id).len();
        let session_projected = session_tabs
            .saturating_add(self.pending_ai_create_count(owner_session_id))
            .saturating_add(incoming);
        if session_projected > MAX_TABS_PER_SESSION {
            return Err("当前会话并发创建标签页达到上限，请等待现有创建完成");
        }
        let global_projected = self
            .tabs
            .len()
            .saturating_add(self.total_pending_ai_creates())
            .saturating_add(incoming);
        if global_projected > MAX_TABS_GLOBAL {
            return Err("全局浏览器标签页并发创建达到上限，请稍后重试");
        }
        self.reserve_pending_ai_create(owner_session_id);
        Ok(self.current_reservation_gen(owner_session_id))
    }

    pub fn release_pending_ai_create(
        &mut self,
        owner_session_id: &str,
        reservation: ReservationGen,
    ) -> bool {
        if reservation.global != self.generation
            || reservation.owner != self.owner_gen(owner_session_id)
        {
            return false;
        }
        let Some(count) = self.pending_ai_creates.get_mut(owner_session_id) else {
            tracing::warn!(
                owner = owner_session_id,
                "pending_ai_creates 重复释放，已忽略"
            );
            return false;
        };
        let Some(next) = count.checked_sub(1) else {
            tracing::warn!(owner = owner_session_id, "pending_ai_creates 下溢，已忽略");
            self.pending_ai_creates.remove(owner_session_id);
            return false;
        };
        if next == 0 {
            self.pending_ai_creates.remove(owner_session_id);
        } else {
            *count = next;
        }
        true
    }

    pub fn clear_pending_ai_create(&mut self, owner_session_id: &str) {
        self.pending_ai_creates.remove(owner_session_id);
        let entry = self
            .owner_generations
            .entry(owner_session_id.to_owned())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    pub fn try_reserve_browser_context(
        &mut self,
        owner_session_id: &str,
    ) -> Option<ReservationGen> {
        if self
            .browser_contexts
            .len()
            .saturating_add(self.pending_browser_contexts)
            >= MAX_TRACKED_BROWSER_CONTEXTS
        {
            return None;
        }
        self.pending_browser_contexts = self.pending_browser_contexts.saturating_add(1);
        Some(self.current_reservation_gen(owner_session_id))
    }

    pub fn release_pending_browser_context(&mut self, reservation: ReservationGen) -> bool {
        if reservation.global != self.generation {
            return false;
        }
        let Some(next) = self.pending_browser_contexts.checked_sub(1) else {
            tracing::warn!("pending_browser_contexts 重复释放或下溢，已忽略");
            return false;
        };
        self.pending_browser_contexts = next;
        true
    }

    /// 原子完成 `Target.createBrowserContext` 预占收尾：同一把锁内扣减全局预占，
    /// 仅当全局与该 `owner_id` 代际均匹配时才写入 `browser_contexts`（防归档后迟到响应复活上下文）。
    pub fn finish_browser_context_reservation(
        &mut self,
        reservation: ReservationGen,
        context_id: Option<&str>,
        owner_id: &str,
    ) -> bool {
        if !self.release_pending_browser_context(reservation) {
            return false;
        }
        if reservation.owner == self.owner_gen(owner_id)
            && let Some(ctx_id) = context_id
        {
            self.record_browser_context(ctx_id, owner_id);
        }
        true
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

    /// 浏览器退出或注册重置时清空全部归属、在途预占与上下文账本，并递增代际号隔离旧连接释放。
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.owner_generations.clear();
        self.tabs.clear();
        self.browser_contexts.clear();
        self.pending_ai_creates.clear();
        self.pending_browser_contexts = 0;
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

    /// 仅清理早于 `cutoff_seq`（含）登记且不在 `live_targets` 中的旧标签，避免并发 `fetch_cdp_targets` 窗口内误清他会话新建标签。
    pub fn prune_missing_before(&mut self, live_targets: &[CdpTargetInfo], cutoff_seq: u64) {
        let live: HashSet<&str> = live_targets.iter().map(|t| t.id.as_str()).collect();
        self.tabs
            .retain(|id, meta| live.contains(id.as_str()) || meta.reg_seq > cutoff_seq);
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
        let owner_pending = self.pending_ai_create_count(owner_session_id);
        let session_over = session_tabs
            .len()
            .saturating_add(owner_pending)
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
        let total_pending = self.total_pending_ai_creates();
        let global_over = remaining_global
            .saturating_add(total_pending)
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
#[path = "web_quota_tests.rs"]
mod bug_tests;

#[cfg(test)]
mod prune_toctou_tests {
    use super::*;

    #[test]
    fn prune_missing_before_preserves_tabs_registered_after_snapshot_seq() {
        let mut quota = SessionTabQuota::default();
        quota.record_tab("old-dead", "s1", 10);
        quota.record_tab("old-alive", "s1", 11);
        let cutoff = quota.current_reg_seq();
        // 模拟 fetch_cdp_targets 在途期间，他会话新登记的标签页（尚未出现在旧快照 live 中）。
        quota.record_tab("concurrent-new", "s2", 12);
        let live = vec![CdpTargetInfo {
            id: "old-alive".into(),
            owner: None,
            reclaimable: false,
            last_used: 0,
            title: "t".into(),
            url: "https://example.com".into(),
            ws_url: "ws://127.0.0.1:9222/devtools/page/old-alive".into(),
        }];
        quota.prune_missing_before(&live, cutoff);
        assert!(quota.owner_of("old-dead").is_none());
        assert_eq!(quota.owner_of("old-alive"), Some("s1"));
        assert_eq!(quota.owner_of("concurrent-new"), Some("s2"));
    }
}
