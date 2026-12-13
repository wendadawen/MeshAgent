//! 共享 Chrome 标签按根会话隔离，持久记录网页地址与浏览器实例标识。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mesh_protocol::CdpTargetInfo;
use serde::{Deserialize, Serialize};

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
    managed: bool,
    tabs: HashMap<String, OwnedTab>,
}

#[derive(Default)]
pub(super) struct TabOwnership {
    storage_path: Option<PathBuf>,
    snapshot: TabSnapshot,
    /// 仅记录自有托管浏览器首次接入时唯一空白启动页，防止抢占外部或并发会话空白页。
    initial_blank: Option<String>,
}

impl TabOwnership {
    pub(super) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("runtime/web-tabs.json");
        let mut snapshot = std::fs::read(&path)
            .ok()
            .map(|bytes| {
                if let Ok(snapshot) = serde_json::from_slice(&bytes) {
                    return snapshot;
                }
                // 老版本只记录归属。保留仍存活的页面，首次同步时补齐 URL。
                let legacy: HashMap<String, String> =
                    serde_json::from_slice(&bytes).unwrap_or_default();
                let tabs = legacy
                    .into_iter()
                    .map(|(id, owner_id)| {
                        (
                            id,
                            OwnedTab {
                                owner_id,
                                url: None,
                                restore_pending: false,
                            },
                        )
                    })
                    .collect();
                TabSnapshot {
                    tabs,
                    ..TabSnapshot::default()
                }
            })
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
            storage_path: Some(path),
            snapshot,
            initial_blank: None,
        }
    }

    fn persist(&self) {
        let Some(path) = self.storage_path.as_ref() else {
            return;
        };
        let write = || -> Result<(), Box<dyn std::error::Error>> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(&self.snapshot)?)?;
            std::fs::rename(tmp, path)?;
            Ok(())
        };
        if let Err(err) = write() {
            tracing::warn!("保存网页标签状态失败: {err}");
        }
    }

    /// 只有调试实例标识变更才保留丢失标签待恢复；同一实例内正常关闭的页面由清单同步删除。
    pub(super) fn select_browser(&mut self, browser: &str, managed: bool, live: &[CdpTargetInfo]) {
        let live_ids: HashSet<&str> = live.iter().map(|target| target.id.as_str()).collect();
        if self.snapshot.browser.as_deref() != Some(browser) {
            let old_managed = self.snapshot.managed;
            self.snapshot.tabs.retain(|id, tab| {
                if live_ids.contains(id.as_str()) {
                    tab.restore_pending = false;
                    true
                } else if tab.restore_pending {
                    true
                } else if old_managed {
                    tab.restore_pending = true;
                    true
                } else {
                    false
                }
            });
            self.initial_blank = (managed
                && live.len() == 1
                && is_blank_url(&live[0].url)
                && !self.snapshot.tabs.contains_key(&live[0].id))
            .then(|| live[0].id.clone());
            self.snapshot.browser = Some(browser.to_owned());
            self.snapshot.managed = managed;
            self.persist();
        } else {
            let mut dirty = false;
            if self.snapshot.managed != managed {
                self.snapshot.managed = managed;
                dirty = true;
            }
            if !managed {
                self.initial_blank = None;
            }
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

    pub(super) fn is_managed(&self) -> bool {
        self.snapshot.managed
    }

    pub(super) fn browser_endpoint(&self) -> Option<&str> {
        self.snapshot.browser.as_deref()
    }

    pub(super) fn managed_endpoint(&self) -> Option<&str> {
        self.snapshot
            .browser
            .as_deref()
            .filter(|_| self.snapshot.managed)
    }

    pub(super) fn pending_restore(&self) -> Vec<(String, OwnedTab)> {
        self.snapshot
            .tabs
            .iter()
            .filter(|(_, tab)| tab.restore_pending)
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
        if target_id.is_empty() || owner_id.trim().is_empty() {
            return false;
        }
        if self.initial_blank.as_deref() == Some(target_id) {
            self.initial_blank = None;
        }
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

    pub(super) fn remove(&mut self, target_id: &str) -> Option<String> {
        if self.initial_blank.as_deref() == Some(target_id) {
            self.initial_blank = None;
        }
        let prev = self.snapshot.tabs.remove(target_id);
        if prev.is_some() {
            self.persist();
        }
        prev.map(|tab| tab.owner_id)
    }

    /// 交互时间不能证明不明标签来源，保留空实现以兼容现有调用方。
    pub(super) fn note_interaction(&mut self, _owner_id: &str) {}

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
        self.register(target_id, &owner, url);
        Some(owner)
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
        if target_id.is_empty() || owner_id.trim().is_empty() {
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

    pub(super) fn sync_and_filter(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: Option<&str>,
    ) -> Vec<CdpTargetInfo> {
        let live_ids: HashSet<&str> = live.iter().map(|t| t.id.as_str()).collect();
        let prev_len = self.snapshot.tabs.len();
        self.snapshot
            .tabs
            .retain(|id, tab| tab.restore_pending || live_ids.contains(id.as_str()));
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
        live.iter()
            .filter(|t| owner_id.is_none_or(|owner| self.owner_of(&t.id) == Some(owner)))
            .cloned()
            .collect()
    }

    pub(super) fn claim_unowned_blank(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: &str,
    ) -> Option<CdpTargetInfo> {
        if !self.snapshot.managed {
            self.initial_blank = None;
            return None;
        }
        let initial_id = self.initial_blank.take()?;
        let found = live.iter().find(|t| {
            t.id == initial_id && !self.snapshot.tabs.contains_key(&t.id) && is_blank_url(&t.url)
        })?;
        self.register(&found.id, owner_id, None);
        Some(found.clone())
    }

    pub(super) fn take_owner_tabs(&mut self, owner_id: &str) -> Vec<String> {
        let mut dirty = false;
        let mut ids = Vec::new();
        self.snapshot.tabs.retain(|id, tab| {
            if tab.owner_id != owner_id {
                return true;
            }
            if !tab.restore_pending {
                ids.push(id.clone());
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
mod tests {
    use super::*;

    fn tab(id: &str, url: &str) -> CdpTargetInfo {
        CdpTargetInfo {
            id: id.into(),
            title: id.into(),
            url: url.into(),
            ws_url: format!("ws://127.0.0.1:9222/devtools/page/{id}"),
        }
    }

    #[test]
    fn isolates_tabs_by_root_owner_and_claims_initial_blank_once() {
        let mut ext = TabOwnership::default();
        let ext_live = vec![tab("ext-0", "chrome://newtab/")];
        ext.select_browser("ws://127.0.0.1:9222/devtools/browser/ext", false, &ext_live);
        assert!(ext.claim_unowned_blank(&ext_live, "root-a").is_none());

        let mut book = TabOwnership::default();
        let initial = vec![tab("t0", "about:blank")];
        book.select_browser("ws://127.0.0.1:9222/devtools/browser/m0", true, &initial);

        assert!(book.sync_and_filter(&initial, Some("root-a")).is_empty());
        let claimed = book.claim_unowned_blank(&initial, "root-a");
        assert_eq!(claimed.as_ref().map(|t| t.id.as_str()), Some("t0"));

        assert!(book.sync_and_filter(&initial, Some("root-b")).is_empty());
        assert!(book.claim_unowned_blank(&initial, "root-b").is_none());

        let with_race = vec![tab("t0", "https://a.test"), tab("t-race", "about:blank")];
        assert!(book.claim_unowned_blank(&with_race, "root-b").is_none());

        book.register("t1", "root-b", None);
        let both = vec![tab("t0", "https://a.test"), tab("t1", "https://b.test")];
        assert_eq!(book.sync_and_filter(&both, Some("root-a"))[0].id, "t0");
        assert_eq!(book.sync_and_filter(&both, Some("root-b"))[0].id, "t1");
    }

    #[test]
    fn claims_popup_tab_by_opener_and_cleans_up_on_archive() {
        let mut book = TabOwnership::default();
        book.register("t0", "root-a", None);
        book.register("t1", "root-b", None);
        assert_eq!(
            book.claim_from_opener("t_popup", Some("t0"), None, Some("https://docs.test"))
                .as_deref(),
            Some("root-a")
        );
        assert_eq!(
            book.claim_from_opener("t_noopener", None, Some("t1"), Some("https://b.test/sub"))
                .as_deref(),
            Some("root-b")
        );
        assert_eq!(
            book.claim_from_opener("t_orphan", Some("t_missing"), None, None),
            None
        );

        book.note_interaction("root-b");
        book.note_interaction("root-a");
        let after = vec![
            tab("t0", "https://a.test"),
            tab("t1", "https://b.test"),
            tab("t_popup", "https://docs.test"),
            tab("t_noopener", "https://b.test/sub"),
            tab("t_orphan", "https://orphan.test"),
            tab("t_unknown", "https://unknown.test"),
        ];
        let a_tabs = book.sync_and_filter(&after, Some("root-a"));
        assert_eq!(a_tabs.len(), 2);
        assert!(a_tabs.iter().any(|t| t.id == "t_popup"));
        assert_eq!(book.sync_and_filter(&after, Some("root-b")).len(), 2);
        assert_eq!(book.owner_of("t_unknown"), None);

        assert_eq!(book.take_owner_tabs("root-a").len(), 2);
        assert_eq!(book.sync_and_filter(&after, Some("root-b")).len(), 2);
    }

    #[test]
    fn proxy_claim_isolates_foreign_pages_and_persists_across_reload() {
        let dir = std::env::temp_dir().join(format!("mesh-web-tabs-{}", uuid::Uuid::new_v4()));
        let mut book = TabOwnership::load(&dir);
        book.register("t-a", "root-a", None);
        book.register("t-b", "root-b", None);

        let cases = [
            ("t-a", None, None, (true, false), Some("root-a")),
            ("t-b", None, None, (false, false), Some("root-b")),
            ("t-unowned", None, None, (false, false), None),
            ("t-pop", Some("t-a"), None, (true, true), Some("root-a")),
            ("t-frame", None, Some("t-a"), (true, true), Some("root-a")),
            ("t-mismatch", Some("t-a"), Some("t-b"), (false, false), None),
            ("t-pop-b", Some("t-b"), None, (false, false), None),
            ("t-frame-b", None, Some("t-b"), (false, false), None),
            ("t-pop-ext", Some("t-ext"), None, (false, false), None),
        ];
        for (tid, op, frame, expect, _) in cases {
            assert_eq!(
                book.claim_proxy_page(tid, op, frame, "root-a", None),
                expect
            );
        }
        assert!(book.register_if_unowned("t-new", "root-a", None));
        assert!(!book.register_if_unowned("t-b", "root-a", None));

        let reloaded = TabOwnership::load(&dir);
        assert_eq!(reloaded.owner_of("t-new"), Some("root-a"));
        for (tid, _, _, _, owner) in cases {
            assert_eq!(reloaded.owner_of(tid), owner);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_managed_browser_restores_last_urls_and_respects_close_and_archive() {
        let dir = std::env::temp_dir().join(format!("mesh-web-restore-{}", uuid::Uuid::new_v4()));
        let mut book = TabOwnership::load(&dir);
        book.select_browser("old", true, &[]);
        for (id, owner, url) in [
            ("a", "root-a", "https://example.test/old"),
            ("b", "root-b", "http://127.0.0.1:18080/report"),
            ("closed", "root-a", "https://example.test/closed"),
            ("archived", "root-c", "https://example.test/archived"),
        ] {
            book.register(id, owner, Some(url));
        }
        book.update_url("a", "https://example.test/current#result");
        book.update_url("a", "about:blank");
        book.remove("closed");
        assert_eq!(book.take_owner_tabs("root-c"), vec!["archived"]);

        let mut reopened = TabOwnership::load(&dir);
        let live = [
            tab("a", "https://example.test/current#result"),
            tab("b", "http://127.0.0.1:18080/report"),
        ];
        reopened.select_browser("old", true, &live);
        assert!(reopened.pending_restore().is_empty());
        // 临时切走再回到原实例时，仍存活的旧页直接恢复归属、不进入待重建列表。
        reopened.select_browser("ext", false, &[]);
        assert_eq!(reopened.pending_restore().len(), 2);
        reopened.select_browser("old", true, &live);
        assert!(reopened.pending_restore().is_empty());
        assert_eq!(reopened.owner_of("a"), Some("root-a"));

        reopened.select_browser("new", true, &[]);
        let mut pending = reopened.pending_restore();
        pending.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending[0].1.url.as_deref(),
            Some("https://example.test/current#result")
        );
        assert_eq!(pending[1].1.owner_id, "root-b");

        let a = tab("new-a", "https://example.test/current#result");
        assert_eq!(reopened.restore_tab("a", &a).as_deref(), Some("root-a"));
        assert_eq!(reopened.take_owner_tabs("root-b"), Vec::<String>::new());
        assert!(reopened.pending_restore().is_empty());
        assert_eq!(TabOwnership::load(&dir).owner_of("new-a"), Some("root-a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_snapshot_preserves_live_owners_drops_dead_and_hides_unknown() {
        let dir = std::env::temp_dir().join(format!("mesh-web-legacy-{}", uuid::Uuid::new_v4()));
        let runtime = dir.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let legacy = r#"{"t-live":"root-a","t-dead":"root-b","t-empty":"  "}"#;
        std::fs::write(runtime.join("web-tabs.json"), legacy).unwrap();

        let mut book = TabOwnership::load(&dir);
        let live = [
            tab("t-live", "https://a.test/child-work"),
            tab("t-unknown", "https://ext.test/other"),
        ];
        book.select_browser("ws://127.0.0.1:9222/devtools/browser/b1", true, &live);
        assert!(book.pending_restore().is_empty());
        assert_eq!(book.owner_of("t-live"), Some("root-a"));
        assert_eq!(book.owner_of("t-dead"), None);
        assert_eq!(book.owner_of("t-unknown"), None);

        let a_tabs = book.sync_and_filter(&live, Some("root-a"));
        assert_eq!(a_tabs.len(), 1);
        assert_eq!(a_tabs[0].id, "t-live");
        assert!(book.sync_and_filter(&live, Some("root-b")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
