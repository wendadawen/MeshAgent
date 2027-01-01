//! `SessionTabQuota` 配额上限、代际隔离与归档竞态确定性回归测试。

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

fn target(id: &str) -> CdpTargetInfo {
    CdpTargetInfo {
        id: id.to_owned(),
        owner: None,
        reclaimable: true,
        last_used: 0,
        title: String::new(),
        url: "about:blank".to_owned(),
        ws_url: format!("ws://127.0.0.1:9222/devtools/page/{id}"),
    }
}

#[test]
fn pending_ai_creates_count_toward_per_session_and_global_limits() {
    let mut quota = SessionTabQuota::default();
    let live_a: Vec<CdpTargetInfo> = (0..6)
        .map(|i| {
            let id = format!("a-{i}");
            quota.record_tab(&id, "sess-a", i as u64);
            target(&id)
        })
        .collect();
    let protected = HashSet::new();

    // 会话 A 已有 6 个存活标签 + 2 个在途预占 -> 再申请 1 个必须驱逐最旧的 a-0。
    quota.reserve_pending_ai_create("sess-a");
    quota.reserve_pending_ai_create("sess-a");
    let evict = quota.eviction_candidates_for_add("sess-a", &live_a, &protected, 1);
    assert_eq!(evict, vec!["a-0".to_owned()]);
    assert!(
        quota
            .try_reserve_pending_ai_create("sess-a", &live_a, &evict, 1)
            .is_ok()
    );
    assert_eq!(quota.pending_ai_create_count("sess-a"), 3);

    // 若 8 个名额全被在途预占占满且无可驱逐存活页，第 9 个并发创建必须直接拒绝。
    let mut full_pending = SessionTabQuota::default();
    for _ in 0..MAX_TABS_PER_SESSION {
        assert!(
            full_pending
                .try_reserve_pending_ai_create("sess-p", &[], &[], 1)
                .is_ok()
        );
    }
    assert!(
        full_pending
            .try_reserve_pending_ai_create("sess-p", &[], &[], 1)
            .is_err()
    );

    // 全局配额：4 个会话各占 8 个在途名额（共 32），第 5 个会话必须被全局上限拦下。
    let mut global_pending = SessionTabQuota::default();
    for s in 0..4 {
        let owner = format!("sess-{s}");
        for _ in 0..MAX_TABS_PER_SESSION {
            assert!(
                global_pending
                    .try_reserve_pending_ai_create(&owner, &[], &[], 1)
                    .is_ok()
            );
        }
    }
    assert_eq!(global_pending.total_pending_ai_creates(), MAX_TABS_GLOBAL);
    assert!(
        global_pending
            .try_reserve_pending_ai_create("sess-overflow", &[], &[], 1)
            .is_err()
    );

    // 存在可驱逐存活页时，全局在途预占同样计入驱逐量。
    let mut global_evict = SessionTabQuota::default();
    let mut live_g = Vec::new();
    for i in 0..28 {
        let id = format!("g-{i}");
        global_evict.record_tab(&id, &format!("s-{}", i / 4), i as u64);
        live_g.push(target(&id));
    }
    for s in 0..4 {
        global_evict.reserve_pending_ai_create(&format!("pending-{s}"));
    }
    let evict_g = global_evict.eviction_candidates_for_add("new-s", &live_g, &protected, 1);
    assert_eq!(evict_g, vec!["g-0".to_owned()]);
    assert!(
        global_evict
            .try_reserve_pending_ai_create("new-s", &live_g, &evict_g, 1)
            .is_ok()
    );
    global_evict.clear();
    assert_eq!(global_evict.total_pending_ai_creates(), 0);
}

#[test]
fn pending_browser_contexts_enforce_global_cap_and_reset_on_clear() {
    let mut quota = SessionTabQuota::default();
    for i in 0..(MAX_TRACKED_BROWSER_CONTEXTS - 1) {
        quota.record_browser_context(&format!("ctx-{i}"), "sess-a");
    }
    let g0 = quota
        .try_reserve_browser_context("sess-a")
        .expect("reserve 256");
    assert!(quota.try_reserve_browser_context("sess-a").is_none());
    assert!(quota.release_pending_browser_context(g0));
    // 重复释放必须返回 false 且不产生下溢。
    assert!(!quota.release_pending_browser_context(g0));
    let g1 = quota
        .try_reserve_browser_context("sess-a")
        .expect("re-reserve");
    assert!(quota.finish_browser_context_reservation(g1, Some("ctx-255"), "sess-a"));
    assert!(quota.is_browser_context_owned_by("ctx-255", "sess-a"));
    assert!(quota.try_reserve_browser_context("sess-a").is_none());
    // clear() 递增全局代际号：旧代际释放不得偷扣新代际预占。
    quota.clear();
    let g_new = quota
        .try_reserve_browser_context("sess-a")
        .expect("new gen");
    assert!(!quota.release_pending_browser_context(g1));
    let tab_old = quota
        .try_reserve_pending_ai_create("sess-a", &[], &[], 1)
        .expect("tab old");
    quota.clear();
    let tab_new = quota
        .try_reserve_pending_ai_create("sess-a", &[], &[], 1)
        .expect("tab new");
    assert!(!quota.release_pending_ai_create("sess-a", tab_old));
    assert_eq!(quota.pending_ai_create_count("sess-a"), 1);
    assert!(quota.release_pending_ai_create("sess-a", tab_new));
    assert!(!quota.release_pending_browser_context(g_new));
}

#[test]
fn archive_and_unarchive_isolate_owner_generation_for_tabs_and_contexts() {
    let mut quota = SessionTabQuota::default();
    // 归档前：会话 A 发起标签与上下文预占。
    let old_tab_a = quota
        .try_reserve_pending_ai_create("sess-a", &[], &[], 1)
        .expect("old tab a");
    let old_ctx_a = quota
        .try_reserve_browser_context("sess-a")
        .expect("old ctx a");
    // 会话 B 不受会话 A 归档影响。
    let tab_b = quota
        .try_reserve_pending_ai_create("sess-b", &[], &[], 1)
        .expect("tab b");

    // 会话 A 归档清零，仅递增 A 的 owner 代际。
    quota.clear_pending_ai_create("sess-a");
    assert_eq!(quota.pending_ai_create_count("sess-a"), 0);
    assert_eq!(quota.pending_ai_create_count("sess-b"), 1);

    // 取消归档后新连接预占。
    let new_tab_a = quota
        .try_reserve_pending_ai_create("sess-a", &[], &[], 1)
        .expect("new tab a");
    assert_ne!(old_tab_a.owner, new_tab_a.owner);
    assert_eq!(old_tab_a.global, new_tab_a.global);

    // 旧连接迟到释放不得偷扣新连接预占；会话 B 仍可正常释放。
    assert!(!quota.release_pending_ai_create("sess-a", old_tab_a));
    assert_eq!(quota.pending_ai_create_count("sess-a"), 1);
    assert!(quota.release_pending_ai_create("sess-a", new_tab_a));
    assert_eq!(quota.pending_ai_create_count("sess-a"), 0);
    assert!(quota.release_pending_ai_create("sess-b", tab_b));

    // 旧上下文迟到响应：归还全局 256 槽位，但因 owner 代际过期不得复活归属记录。
    assert!(quota.finish_browser_context_reservation(old_ctx_a, Some("ctx-zombie"), "sess-a"));
    assert!(!quota.is_browser_context_owned_by("ctx-zombie", "sess-a"));
}
