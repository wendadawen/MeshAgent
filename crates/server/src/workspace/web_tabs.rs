//! 共享 Chrome 标签页的根会话归属管理：按根会话（父会话与子会话共享）隔离标签列表，同时复用同一持久化登录态。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use mesh_protocol::CdpTargetInfo;

/// 交互后自动归属弹窗新标签（如 `<a target="_blank">`）的时间窗口。
const POPUP_CLAIM_WINDOW: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct TabOwnership {
    owners: HashMap<String, String>,
    known: HashSet<String>,
    last_interaction: Option<(String, Instant)>,
}

impl TabOwnership {
    pub(super) fn register(&mut self, target_id: &str, owner_id: &str) {
        self.owners
            .insert(target_id.to_owned(), owner_id.to_owned());
        self.known.insert(target_id.to_owned());
    }

    pub(super) fn remove(&mut self, target_id: &str) {
        self.owners.remove(target_id);
        self.known.remove(target_id);
    }

    pub(super) fn note_interaction(&mut self, owner_id: &str) {
        self.last_interaction = Some((owner_id.to_owned(), Instant::now()));
    }

    /// 同步存活标签并按根会话筛选；处于交互窗口内由页面弹出的新标签自动归入当前根会话。
    pub(super) fn sync_and_filter(
        &mut self,
        live: &[CdpTargetInfo],
        owner_id: Option<&str>,
    ) -> Vec<CdpTargetInfo> {
        let live_ids: HashSet<&str> = live.iter().map(|t| t.id.as_str()).collect();
        self.owners.retain(|id, _| live_ids.contains(id.as_str()));
        self.known.retain(|id| live_ids.contains(id.as_str()));

        if let Some(owner) = owner_id {
            let can_claim_popup = self
                .last_interaction
                .as_ref()
                .is_some_and(|(o, at)| o == owner && at.elapsed() <= POPUP_CLAIM_WINDOW);
            if can_claim_popup {
                for target in live {
                    if !self.known.contains(&target.id) && !self.owners.contains_key(&target.id) {
                        self.owners.insert(target.id.clone(), owner.to_owned());
                    }
                }
            }
        }

        for target in live {
            self.known.insert(target.id.clone());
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

        // 另一根会话不能认领已被 root-a 占用的空白页，也看不到 root-a 的标签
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

        // root-a 点击链接弹出新标签 t_popup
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

        // 归档 root-a 只清理 root-a 名下标签，不影响 root-b
        let closed = book.take_owner_tabs("root-a");
        assert_eq!(closed.len(), 2);
        assert_eq!(book.sync_and_filter(&after, Some("root-b")).len(), 1);
    }
}
