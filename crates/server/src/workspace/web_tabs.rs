//! 共享 Chrome 标签页的根会话归属管理：按根会话（父会话与子会话共享）隔离标签列表，持久化至 `runtime/web-tabs.json`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mesh_protocol::CdpTargetInfo;

/// 交互后自动归属弹窗新标签（如 `<a target="_blank">`）的时间窗口。
const POPUP_CLAIM_WINDOW: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct TabOwnership {
    storage_path: Option<PathBuf>,
    owners: HashMap<String, String>,
    known: HashSet<String>,
    last_interaction: Option<(String, Instant)>,
}

impl TabOwnership {
    /// 从 `~/.meshagent/runtime/web-tabs.json` 恢复未过期标签归属（Hub 重启/升级后保留既有 Chrome 标签映射）。
    pub(super) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("runtime").join("web-tabs.json");
        let owners = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, String>>(&bytes).ok())
            .unwrap_or_default();
        let known = owners.keys().cloned().collect();
        Self {
            storage_path: Some(path),
            owners,
            known,
            last_interaction: None,
        }
    }

    fn persist(&self) {
        let Some(ref path) = self.storage_path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&self.owners) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub(super) fn owner_ids(&self) -> Vec<String> {
        self.owners
            .values()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    pub(super) fn owner_of(&self, target_id: &str) -> Option<&str> {
        self.owners.get(target_id).map(String::as_str)
    }

    pub(super) fn register(&mut self, target_id: &str, owner_id: &str) -> bool {
        let changed = self.owners.get(target_id).map(String::as_str) != Some(owner_id);
        self.owners
            .insert(target_id.to_owned(), owner_id.to_owned());
        self.known.insert(target_id.to_owned());
        if changed {
            self.persist();
        }
        changed
    }

    pub(super) fn remove(&mut self, target_id: &str) -> Option<String> {
        self.known.remove(target_id);
        let prev = self.owners.remove(target_id);
        if prev.is_some() {
            self.persist();
        }
        prev
    }

    pub(super) fn note_interaction(&mut self, owner_id: &str) {
        self.last_interaction = Some((owner_id.to_owned(), Instant::now()));
    }

    /// 供薄 CDP 代理在 `Target.attachedToTarget` 时判定页面归属：返回 `(是否属于本根会话, 是否新认领)`。
    pub(super) fn claim_proxy_page(
        &mut self,
        target_id: &str,
        opener_id: Option<&str>,
        owner_id: &str,
        creating: bool,
    ) -> (bool, bool) {
        if let Some(existing) = self.owners.get(target_id) {
            return (existing == owner_id, false);
        }
        let opener_owned = opener_id.is_some_and(|op| self.owner_of(op) == Some(owner_id));
        if creating || opener_owned {
            self.register(target_id, owner_id);
            return (true, true);
        }
        (false, false)
    }

    /// 同步存活标签并按根会话筛选；处于交互窗口内由页面弹出的新标签自动归入当前根会话。
    pub(super) fn sync_and_filter(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: Option<&str>,
    ) -> Vec<CdpTargetInfo> {
        let live_ids: HashSet<&str> = live.iter().map(|t| t.id.as_str()).collect();
        let prev_len = self.owners.len();
        self.owners.retain(|id, _| live_ids.contains(id.as_str()));
        self.known.retain(|id| live_ids.contains(id.as_str()));
        let mut dirty = self.owners.len() != prev_len;

        if let Some(owner) = owner_id {
            let can_claim_popup = self
                .last_interaction
                .as_ref()
                .is_some_and(|(o, at)| o == owner && at.elapsed() <= POPUP_CLAIM_WINDOW);
            if can_claim_popup {
                for target in live {
                    if !self.known.contains(&target.id) && !self.owners.contains_key(&target.id) {
                        self.owners.insert(target.id.clone(), owner.to_owned());
                        dirty = true;
                    }
                }
            }
        }

        for target in live {
            self.known.insert(target.id.clone());
        }
        if dirty {
            self.persist();
        }

        match owner_id {
            Some(owner) => live
                .iter()
                .filter(|t| self.owners.get(&t.id).map(String::as_str) == Some(owner))
                .cloned()
                .collect(),
            None => live.to_vec(),
        }
    }

    /// 首次进入某根会话且尚无专属标签时，优先认领浏览器自带的未归属空白页，避免冗余空白标签。
    pub(super) fn claim_unowned_blank(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: &str,
    ) -> Option<CdpTargetInfo> {
        let found = live
            .iter()
            .find(|t| !self.owners.contains_key(&t.id) && is_blank_url(&t.url))?;
        self.register(&found.id, owner_id);
        Some(found.clone())
    }

    /// 取出并注销指定根会话名下的全部标签 ID（供根会话归档时关闭对应标签页）。
    pub(super) fn take_owner_tabs(&mut self, owner_id: &str) -> Vec<String> {
        let ids: Vec<String> = self
            .owners
            .iter()
            .filter_map(|(tid, owner)| (owner == owner_id).then_some(tid.clone()))
            .collect();
        for id in &ids {
            self.owners.remove(id);
            self.known.remove(id);
        }
        if !ids.is_empty() {
            self.persist();
        }
        ids
    }
}

fn is_blank_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty()
        || trimmed == "about:blank"
        || trimmed == "chrome://newtab/"
        || trimmed == "chrome://newtab"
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

        book.register("t1", "root-b");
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
        book.register("t0", "root-a");
        book.register("t1", "root-b");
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
        book.register("t-a", "root-a");
        book.register("t-b", "root-b");

        assert_eq!(
            book.claim_proxy_page("t-a", None, "root-a", false),
            (true, false)
        );
        assert_eq!(
            book.claim_proxy_page("t-b", None, "root-a", false),
            (false, false)
        );
        assert_eq!(
            book.claim_proxy_page("t-new", None, "root-a", true),
            (true, true)
        );
        assert_eq!(
            book.claim_proxy_page("t-pop", Some("t-a"), "root-a", false),
            (true, true)
        );

        let reloaded = TabOwnership::load(&dir);
        assert_eq!(reloaded.owner_of("t-a"), Some("root-a"));
        assert_eq!(reloaded.owner_of("t-b"), Some("root-b"));
        assert_eq!(reloaded.owner_of("t-new"), Some("root-a"));
        assert_eq!(reloaded.owner_of("t-pop"), Some("root-a"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
