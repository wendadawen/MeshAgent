//! `TabOwnership` 归属隔离与持久化恢复单元测试。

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
fn stale_list_cannot_erase_a_newly_registered_tab() {
    let mut book = TabOwnership::default();
    book.register("old", "root", None);
    let observed = book.known_ids();
    book.register("new", "root", None);
    book.sync_and_filter(&[], "root", &observed);
    assert_eq!(book.owner_of("old"), None);
    assert_eq!(book.owner_of("new"), Some("root"));
}

#[test]
fn isolates_tabs_by_root_owner_and_claims_initial_blank_once() {
    let mut book = TabOwnership::default();
    let initial = vec![tab("t0", "about:blank")];
    book.select_browser("ws://127.0.0.1:9222/devtools/browser/m0", &initial);

    assert!(
        book.sync_and_filter(&initial, "root-a", &book.known_ids())
            .is_empty()
    );
    let claimed = book.claim_unowned_blank(&initial, "root-a");
    assert_eq!(claimed.as_ref().map(|t| t.id.as_str()), Some("t0"));

    assert!(
        book.sync_and_filter(&initial, "root-b", &book.known_ids())
            .is_empty()
    );
    assert!(
        book.sync_and_filter(&initial, "", &book.known_ids())
            .is_empty()
    );
    assert!(book.claim_unowned_blank(&initial, "root-b").is_none());

    let with_race = vec![tab("t0", "https://a.test"), tab("t-race", "about:blank")];
    assert!(book.claim_unowned_blank(&with_race, "root-b").is_none());

    book.register("t1", "root-b", None);
    let both = vec![tab("t0", "https://a.test"), tab("t1", "https://b.test")];
    assert_eq!(
        book.sync_and_filter(&both, "root-a", &book.known_ids())[0].id,
        "t0"
    );
    assert_eq!(
        book.sync_and_filter(&both, "root-b", &book.known_ids())[0].id,
        "t1"
    );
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

    let after = vec![
        tab("t0", "https://a.test"),
        tab("t1", "https://b.test"),
        tab("t_popup", "https://docs.test"),
        tab("t_noopener", "https://b.test/sub"),
        tab("t_orphan", "https://orphan.test"),
        tab("t_unknown", "https://unknown.test"),
    ];
    let a_tabs = book.sync_and_filter(&after, "root-a", &book.known_ids());
    assert_eq!(a_tabs.len(), 2);
    assert!(a_tabs.iter().any(|t| t.id == "t_popup"));
    assert_eq!(
        book.sync_and_filter(&after, "root-b", &book.known_ids())
            .len(),
        2
    );
    assert_eq!(book.owner_of("t_unknown"), None);

    assert_eq!(book.take_owner_tabs("root-a").len(), 2);
    assert_eq!(
        book.sync_and_filter(&after, "root-b", &book.known_ids())
            .len(),
        2
    );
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
    book.select_browser("old", &[]);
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
    reopened.select_browser("old", &live);
    assert!(reopened.pending_restore().is_empty());
    // 实例切换后原页进入待恢复；若重新连回原实例且页面仍存活则直接恢复归属。
    reopened.select_browser("other", &[]);
    assert_eq!(reopened.pending_restore().len(), 2);
    reopened.select_browser("old", &live);
    assert!(reopened.pending_restore().is_empty());
    assert_eq!(reopened.owner_of("a"), Some("root-a"));

    reopened.select_browser("new", &[]);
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
