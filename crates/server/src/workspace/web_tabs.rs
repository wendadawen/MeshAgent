//! 托管隔离 Chrome 标签按根会话严格隔离，持久记录网页地址与浏览器实例标识。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mesh_protocol::CdpTargetInfo;
use serde::{Deserialize, Serialize};

use crate::workspace::private_fs::{ensure_runtime_subdir, write_private_atomic};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct OwnedTab {
    pub owner_id: String,
    pub url: Option<String>,
    #[serde(default)]
    restore_pending: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct TabSnapshot {
    browser: Option<String>,
    tabs: HashMap<String, OwnedTab>,
    #[serde(default)]
    closing: HashMap<String, String>,
}

#[derive(Default)]
pub(super) struct TabOwnership {
    data_dir: Option<PathBuf>,
    snapshot: TabSnapshot,
    generations: HashMap<String, u64>,
    /// 记录托管隔离浏览器首次接入时的唯一空白启动页，供首个新建标签复用并避免泄漏空白页。
    initial_blank: Option<String>,
}

impl TabOwnership {
    pub(super) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("runtime/web-tabs.json");
        let mut snapshot: TabSnapshot = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        snapshot.tabs.retain(|id, tab| {
            tab.url = tab
                .url
                .as_deref()
                .and_then(restorable_url)
                .map(str::to_owned);
            !id.is_empty() && !tab.owner_id.trim().is_empty()
        });
        Self {
            data_dir: Some(data_dir.to_owned()),
            snapshot,
            generations: HashMap::new(),
            initial_blank: None,
        }
    }

    fn persist(&self) {
        let Some(data_dir) = self.data_dir.as_ref() else {
            return;
        };
        let write = || -> Result<(), Box<dyn std::error::Error>> {
            let runtime = ensure_runtime_subdir(data_dir, None)?;
            let payload = serde_json::to_vec(&self.snapshot)?;
            write_private_atomic(&runtime.join("web-tabs.json"), &payload)?;
            Ok(())
        };
        if let Err(err) = write() {
            tracing::warn!("保存网页标签状态失败: {err}");
        }
    }

    /// 只有调试实例标识变更才保留丢失标签待恢复；同一实例内正常关闭的页面由清单同步删除。
    pub(super) fn select_browser(&mut self, browser: &str, live: &[CdpTargetInfo]) {
        let live_ids: HashSet<&str> = live.iter().map(|target| target.id.as_str()).collect();
        if self.snapshot.browser.as_deref() != Some(browser) {
            self.snapshot.closing.clear();
            for (id, tab) in &mut self.snapshot.tabs {
                tab.restore_pending = !live_ids.contains(id.as_str());
            }
            self.initial_blank = (live.len() == 1
                && is_blank_url(&live[0].url)
                && !self.snapshot.tabs.contains_key(&live[0].id))
            .then(|| live[0].id.clone());
            self.snapshot.browser = Some(browser.to_owned());
            self.persist();
        } else {
            let mut dirty = false;
            for (id, tab) in &mut self.snapshot.tabs {
                if tab.restore_pending && live_ids.contains(id.as_str()) {
                    tab.restore_pending = false;
                    dirty = true;
                }
            }
            if dirty {
                self.persist();
            }
        }
    }

    pub(super) fn is_browser(&self, browser: &str) -> bool {
        self.snapshot.browser.as_deref() == Some(browser)
    }

    pub(super) fn browser_endpoint(&self) -> Option<&str> {
        self.snapshot.browser.as_deref()
    }

    #[cfg(test)]
    pub(super) fn pending_restore(&self) -> Vec<(String, OwnedTab)> {
        self.snapshot
            .tabs
            .iter()
            .filter(|(_, tab)| tab.restore_pending)
            .map(|(id, tab)| (id.clone(), tab.clone()))
            .collect()
    }

    /// 仅返回当前根会话名下待恢复的历史标签，避免打开一个网页时把所有旧会话网页全部唤醒吃爆内存。
    pub(super) fn pending_restore_for(&self, owner_id: &str) -> Vec<(String, OwnedTab)> {
        let owner = owner_id.trim();
        if owner.is_empty() {
            return Vec::new();
        }
        self.snapshot
            .tabs
            .iter()
            .filter(|(_, tab)| tab.restore_pending && tab.owner_id == owner)
            .map(|(id, tab)| (id.clone(), tab.clone()))
            .collect()
    }

    pub(super) fn restore_tab(&mut self, old_id: &str, target: &CdpTargetInfo) -> Option<String> {
        let tab = self.snapshot.tabs.get(old_id)?;
        if !tab.restore_pending {
            return None;
        }
        let owner = tab.owner_id.clone();
        let url = tab.url.clone();
        self.snapshot.tabs.remove(old_id);
        self.register(&target.id, &owner, url.as_deref());
        Some(owner)
    }

    pub(super) fn owner_of(&self, target_id: &str) -> Option<&str> {
        self.snapshot
            .tabs
            .get(target_id)
            .filter(|tab| !tab.restore_pending)
            .map(|tab| tab.owner_id.as_str())
    }

    pub(super) fn register(&mut self, target_id: &str, owner_id: &str, url: Option<&str>) -> bool {
        if target_id.is_empty()
            || owner_id.trim().is_empty()
            || self.snapshot.closing.contains_key(target_id)
        {
            return false;
        }
        self.clear_initial_blank_if(target_id);
        if self.owner_of(target_id) == Some(owner_id) {
            self.update_url(target_id, url.unwrap_or_default());
            return false;
        }
        self.snapshot.tabs.insert(
            target_id.to_owned(),
            OwnedTab {
                owner_id: owner_id.to_owned(),
                url: url.and_then(restorable_url).map(str::to_owned),
                restore_pending: false,
            },
        );
        self.persist();
        true
    }

    /// 仅在目标无主或已归属本会话时登记，绝不覆盖其他会话标签。
    pub(super) fn register_if_unowned(
        &mut self,
        target_id: &str,
        owner_id: &str,
        url: Option<&str>,
    ) -> bool {
        if self.owner_of(target_id).is_some_and(|o| o != owner_id) {
            return false;
        }
        self.register(target_id, owner_id, url) || self.owner_of(target_id) == Some(owner_id)
    }

    pub(super) fn update_url(&mut self, target_id: &str, url: &str) {
        if self.record_url(target_id, url) {
            self.persist();
        }
    }

    fn record_url(&mut self, target_id: &str, url: &str) -> bool {
        let Some(url) = restorable_url(url) else {
            return false;
        };
        let Some(tab) = self.snapshot.tabs.get_mut(target_id) else {
            return false;
        };
        if tab.restore_pending || tab.url.as_deref() == Some(url) {
            return false;
        }
        tab.url = Some(url.to_owned());
        true
    }

    fn clear_initial_blank_if(&mut self, target_id: &str) {
        if self.initial_blank.as_deref() == Some(target_id) {
            self.initial_blank = None;
        }
    }

    pub(super) fn remove(&mut self, target_id: &str) -> Option<String> {
        self.clear_initial_blank_if(target_id);
        let prev = self.snapshot.tabs.remove(target_id);
        if prev.is_some() {
            self.persist();
        }
        prev.map(|tab| tab.owner_id)
    }

    fn verified_opener_owner(&self, opener: Option<&str>, frame: Option<&str>) -> Option<&str> {
        let frame_owner = frame
            .filter(|s| !s.is_empty())
            .and_then(|id| self.owner_of(id));
        match opener.filter(|s| !s.is_empty()) {
            Some(id) => self
                .owner_of(id)
                .filter(|&o| frame_owner.is_none_or(|f| f == o)),
            None => frame_owner,
        }
    }

    /// 仅在目标尚无归属且具备可核实来源（openerId 或主框架 openerFrameId）时继承原会话归属。
    pub(super) fn claim_from_opener(
        &mut self,
        target_id: &str,
        opener_id: Option<&str>,
        opener_frame_id: Option<&str>,
        url: Option<&str>,
    ) -> Option<String> {
        if target_id.is_empty() || self.owner_of(target_id).is_some() {
            return None;
        }
        let owner = self
            .verified_opener_owner(opener_id, opener_frame_id)?
            .to_owned();
        self.register(target_id, &owner, url).then_some(owner)
    }

    /// 代理层校验页面归属：仅放行已归属本会话页面或由可核实 openerId / openerFrameId 派生的页面。
    pub(super) fn claim_proxy_page(
        &mut self,
        target_id: &str,
        opener_id: Option<&str>,
        opener_frame_id: Option<&str>,
        owner_id: &str,
        url: Option<&str>,
    ) -> (bool, bool) {
        if target_id.is_empty()
            || owner_id.trim().is_empty()
            || self.snapshot.closing.contains_key(target_id)
        {
            return (false, false);
        }
        if let Some(existing) = self.owner_of(target_id) {
            let owned = existing == owner_id;
            if owned && let Some(url) = url {
                self.update_url(target_id, url);
            }
            return (owned, false);
        }
        if self.verified_opener_owner(opener_id, opener_frame_id) == Some(owner_id) {
            self.register(target_id, owner_id, url);
            return (true, true);
        }
        (false, false)
    }

    pub(super) fn known_ids(&self) -> HashSet<String> {
        self.snapshot.tabs.keys().cloned().collect()
    }

    /// 同步存活标签并严格按 `owner_id` 过滤（强制归属，绝不因空会话绕过隔离）。
    pub(super) fn sync_and_filter(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: &str,
        observed: &HashSet<String>,
    ) -> Vec<CdpTargetInfo> {
        let live_ids: HashSet<&str> = live.iter().map(|t| t.id.as_str()).collect();
        let prev_len = self.snapshot.tabs.len();
        // 拉取清单期间监听器或代理新登记的页面不在旧快照中，不能据此删除。
        self.snapshot.tabs.retain(|id, tab| {
            tab.restore_pending || !observed.contains(id) || live_ids.contains(id.as_str())
        });
        if let Some(initial) = self.initial_blank.as_deref()
            && !live.iter().any(|t| {
                t.id == initial && is_blank_url(&t.url) && !self.snapshot.tabs.contains_key(&t.id)
            })
        {
            self.initial_blank = None;
        }
        let mut dirty = self.snapshot.tabs.len() != prev_len;
        for target in live {
            dirty |= self.record_url(&target.id, &target.url);
        }
        if dirty {
            self.persist();
        }
        let owner = owner_id.trim();
        if owner.is_empty() {
            return Vec::new();
        }
        live.iter()
            .filter(|t| self.owner_of(&t.id) == Some(owner))
            .cloned()
            .collect()
    }

    pub(super) fn claim_unowned_blank(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: &str,
    ) -> Option<CdpTargetInfo> {
        let initial_id = self.initial_blank.take()?;
        let found = live.iter().find(|t| {
            t.id == initial_id && !self.snapshot.tabs.contains_key(&t.id) && is_blank_url(&t.url)
        })?;
        self.register(&found.id, owner_id, None)
            .then(|| found.clone())
    }

    pub(super) fn generation(&self, owner: &str) -> u64 {
        self.generations.get(owner).copied().unwrap_or_default()
    }

    pub(super) fn closing_ids(&self, owner: Option<&str>) -> Vec<String> {
        self.snapshot
            .closing
            .iter()
            .filter(|(_, o)| owner.is_none_or(|v| v == *o))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn confirm_closed(&mut self, ids: &[String]) {
        for id in ids {
            self.snapshot.closing.remove(id);
        }
        self.persist();
    }

    pub(super) fn queue_close(&mut self, id: &str, owner: &str) {
        self.snapshot
            .closing
            .insert(id.to_owned(), owner.to_owned());
        self.persist();
    }

    pub(super) fn take_owner_tabs(&mut self, owner_id: &str) -> Vec<String> {
        *self.generations.entry(owner_id.to_owned()).or_default() += 1;
        let mut dirty = false;
        let mut ids = Vec::new();
        self.snapshot.tabs.retain(|id, tab| {
            if tab.owner_id != owner_id {
                return true;
            }
            if !tab.restore_pending {
                ids.push(id.clone());
                self.snapshot
                    .closing
                    .insert(id.clone(), owner_id.to_owned());
            }
            dirty = true;
            false
        });
        if dirty {
            self.persist();
        }
        ids
    }
}

fn restorable_url(url: &str) -> Option<&str> {
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?
        .split(['/', '?', '#'])
        .next()?;
    let clean = !host.is_empty() && !host.contains('@') && url.len() <= 8192;
    (clean && !url.bytes().any(|b| b.is_ascii_control() || b == b' ')).then_some(url)
}

fn is_blank_url(url: &str) -> bool {
    matches!(
        url.trim(),
        "" | "about:blank" | "chrome://newtab/" | "chrome://newtab"
    )
}

#[cfg(test)]
#[path = "web_tabs_tests.rs"]
mod tests;
