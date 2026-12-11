//! 共享 Chrome 标签按根会话隔离，持久记录网页地址与浏览器实例标识。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mesh_protocol::CdpTargetInfo;
use serde::{Deserialize, Serialize};

const POPUP_CLAIM_WINDOW: Duration = Duration::from_secs(15);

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
    known: HashSet<String>,
    last_interaction: Option<(String, Instant)>,
}

impl TabOwnership {
    pub(super) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("runtime/web-tabs.json");
        let snapshot = std::fs::read(&path)
            .ok()
            .map(|bytes| {
                if let Ok(snapshot) = serde_json::from_slice(&bytes) {
                    return snapshot;
                }
                // 老版本只记录归属。保留仍存活的页面，首次同步时补齐 URL。
                let legacy =
                    serde_json::from_slice::<HashMap<String, String>>(&bytes).unwrap_or_default();
                TabSnapshot {
                    tabs: legacy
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
                        .collect(),
                    ..TabSnapshot::default()
                }
            })
            .unwrap_or_default();
        let known = snapshot.tabs.keys().cloned().collect();
        Self {
            storage_path: Some(path),
            snapshot,
            known,
            last_interaction: None,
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
        if self.snapshot.browser.as_deref() != Some(browser) {
            let old_managed = self.snapshot.managed;
            self.known = live.iter().map(|target| target.id.clone()).collect();
            self.last_interaction = None;
            self.snapshot.tabs.retain(|id, tab| {
                if tab.restore_pending || self.known.contains(id) {
                    true
                } else if old_managed {
                    tab.restore_pending = true;
                    true
                } else {
                    false
                }
            });
            self.snapshot.browser = Some(browser.to_owned());
            self.snapshot.managed = managed;
            self.persist();
        } else if self.snapshot.managed != managed {
            self.snapshot.managed = managed;
            self.persist();
        }
    }

    pub(super) fn is_browser(&self, browser: &str) -> bool {
        self.snapshot.browser.as_deref() == Some(browser)
    }

    pub(super) fn is_managed(&self) -> bool {
        self.snapshot.managed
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
        self.known.insert(target_id.to_owned());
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
        self.known.remove(target_id);
        let prev = self.snapshot.tabs.remove(target_id);
        if prev.is_some() {
            self.persist();
        }
        prev.map(|tab| tab.owner_id)
    }

    pub(super) fn note_interaction(&mut self, owner_id: &str) {
        self.last_interaction = Some((owner_id.to_owned(), Instant::now()));
    }

    pub(super) fn claim_proxy_page(
        &mut self,
        target_id: &str,
        opener_id: Option<&str>,
        owner_id: &str,
        creating: bool,
        url: Option<&str>,
    ) -> (bool, bool) {
        if let Some(existing) = self.owner_of(target_id) {
            let owned = existing == owner_id;
            if owned && let Some(url) = url {
                self.update_url(target_id, url);
            }
            return (owned, false);
        }
        let opener_owned = opener_id.is_some_and(|op| self.owner_of(op) == Some(owner_id));
        if creating || opener_owned {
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
        self.known.retain(|id| live_ids.contains(id.as_str()));
        let mut dirty = self.snapshot.tabs.len() != prev_len;
        if let Some(owner) = owner_id
            && self
                .last_interaction
                .as_ref()
                .is_some_and(|(id, at)| id == owner && at.elapsed() <= POPUP_CLAIM_WINDOW)
        {
            for target in live {
                if !self.known.contains(&target.id) && !self.snapshot.tabs.contains_key(&target.id)
                {
                    self.snapshot.tabs.insert(
                        target.id.clone(),
                        OwnedTab {
                            owner_id: owner.to_owned(),
                            url: restorable_url(&target.url).map(str::to_owned),
                            restore_pending: false,
                        },
                    );
                    dirty = true;
                }
            }
        }
        for target in live {
            self.known.insert(target.id.clone());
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
        let found = live
            .iter()
            .find(|t| !self.snapshot.tabs.contains_key(&t.id) && is_blank_url(&t.url))?;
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
        for id in &ids {
            self.known.remove(id);
        }
        if dirty {
            self.persist();
        }
        ids
    }
}

fn restorable_url(url: &str) -> Option<&str> {
    let authority = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?
        .split(['/', '?', '#'])
        .next()?;
    (!authority.is_empty()
        && !authority.contains('@')
        && url.len() <= 8192
        && !url
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' '))
    .then_some(url)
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
        let mut book = TabOwnership::default();
        let initial = vec![tab("t0", "about:blank")];

        assert!(book.sync_and_filter(&initial, Some("root-a")).is_empty());
        let claimed = book.claim_unowned_blank(&initial, "root-a");
        assert_eq!(claimed.as_ref().map(|t| t.id.as_str()), Some("t0"));

        assert!(book.sync_and_filter(&initial, Some("root-b")).is_empty());
        assert!(book.claim_unowned_blank(&initial, "root-b").is_none());

        book.register("t1", "root-b", None);
        let both = vec![tab("t0", "https://a.test"), tab("t1", "https://b.test")];
        let a_tabs = book.sync_and_filter(&both, Some("root-a"));
        let b_tabs = book.sync_and_filter(&both, Some("root-b"));
        assert_eq!(a_tabs.len(), 1);
        assert_eq!(a_tabs[0].id, "t0");
        assert_eq!(b_tabs.len(), 1);
        assert_eq!(b_tabs[0].id, "t1");
    }

    #[test]
    fn claims_popup_tab_for_interacting_owner_and_cleans_up_on_archive() {
        let mut book = TabOwnership::default();
        book.register("t0", "root-a", None);
        book.register("t1", "root-b", None);
        let before = vec![tab("t0", "https://a.test"), tab("t1", "https://b.test")];
        assert_eq!(book.sync_and_filter(&before, Some("root-a")).len(), 1);

        book.note_interaction("root-a");
        let after = vec![
            tab("t0", "https://a.test"),
            tab("t1", "https://b.test"),
            tab("t_popup", "https://docs.test"),
        ];
        let a_tabs = book.sync_and_filter(&after, Some("root-a"));
        assert_eq!(a_tabs.len(), 2);
        assert!(a_tabs.iter().any(|t| t.id == "t_popup"));
        assert_eq!(book.sync_and_filter(&after, Some("root-b")).len(), 1);

        let closed = book.take_owner_tabs("root-a");
        assert_eq!(closed.len(), 2);
        assert_eq!(book.sync_and_filter(&after, Some("root-b")).len(), 1);
    }

    #[test]
    fn proxy_claim_isolates_foreign_pages_and_persists_across_reload() {
        let dir = std::env::temp_dir().join(format!("mesh-web-tabs-{}", uuid::Uuid::new_v4()));
        let mut book = TabOwnership::load(&dir);
        book.register("t-a", "root-a", None);
        book.register("t-b", "root-b", None);

        assert_eq!(
            book.claim_proxy_page("t-a", None, "root-a", false, None),
            (true, false)
        );
        assert_eq!(
            book.claim_proxy_page("t-b", None, "root-a", false, None),
            (false, false)
        );
        assert_eq!(
            book.claim_proxy_page("t-new", None, "root-a", true, None),
            (true, true)
        );
        assert_eq!(
            book.claim_proxy_page("t-pop", Some("t-a"), "root-a", false, None),
            (true, true)
        );

        let reloaded = TabOwnership::load(&dir);
        assert_eq!(reloaded.owner_of("t-a"), Some("root-a"));
        assert_eq!(reloaded.owner_of("t-b"), Some("root-b"));
        assert_eq!(reloaded.owner_of("t-new"), Some("root-a"));
        assert_eq!(reloaded.owner_of("t-pop"), Some("root-a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_managed_browser_restores_last_urls_and_respects_close_and_archive() {
        let dir = std::env::temp_dir().join(format!("mesh-web-restore-{}", uuid::Uuid::new_v4()));
        let mut book = TabOwnership::load(&dir);
        book.select_browser("old", true, &[]);
        book.register("a", "root-a", Some("https://example.test/old"));
        book.register("b", "root-b", Some("http://127.0.0.1:18080/report"));
        book.register("closed", "root-a", Some("https://example.test/closed"));
        book.register("archived", "root-c", Some("https://example.test/archived"));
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
}
