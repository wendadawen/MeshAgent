use super::*;

#[test]
fn focus_detects_other_active_desktop_presence_for_notification_suppression() {
    let reg = FocusRegistry::default();
    let desktop = Uuid::new_v4();
    let mobile = Uuid::new_v4();

    reg.set(desktop, Some("s1".into()), true, true, StreamFilter::All);
    reg.set(mobile, Some("s2".into()), true, false, StreamFilter::All);

    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(desktop, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s2")));
    assert!(!reg.has_other_desktop_viewing(mobile, None));

    reg.set(desktop, Some("s1".into()), false, true, StreamFilter::All);
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

    reg.remove(desktop);
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));
}

#[test]
fn stream_filter_skips_only_unwatched_sessions_and_respects_none_and_all() {
    let reg = FocusRegistry::default();
    let conn = Uuid::new_v4();
    assert!(!reg.should_skip_body_stream(conn, Some("s1")));

    reg.set(
        conn,
        Some("s1".into()),
        true,
        false,
        StreamFilter::Session {
            session_id: " s1 ".into(),
        },
    );
    assert!(!reg.should_skip_body_stream(conn, Some("s1")));
    assert!(reg.should_skip_body_stream(conn, Some("s2")));
    assert!(!reg.should_skip_body_stream(conn, None));

    reg.set(conn, None, false, false, StreamFilter::None);
    assert!(reg.should_skip_body_stream(conn, Some("s1")));
    assert!(reg.should_skip_body_stream(conn, Some("s2")));

    reg.set(
        conn,
        None,
        true,
        false,
        StreamFilter::Session {
            session_id: "   ".into(),
        },
    );
    assert!(reg.should_skip_body_stream(conn, Some("s1")));

    reg.set(conn, None, false, true, StreamFilter::All);
    assert!(!reg.should_skip_body_stream(conn, Some("s1")));
    assert!(!reg.is_watching_session(conn, Some("s1")));

    reg.set(
        conn,
        Some("c1".into()),
        true,
        true,
        StreamFilter::Session {
            session_id: " c1 ".into(),
        },
    );
    assert!(reg.is_watching_session(conn, Some("c1")));
    assert!(!reg.is_watching_session(conn, Some("c2")));
    assert!(!reg.is_watching_session(conn, None));

    reg.set(conn, None, false, false, StreamFilter::None);
    assert!(!reg.is_watching_session(conn, Some("c1")));
}

#[test]
fn apply_suppress_notify_marks_only_successful_non_interrupted_turns_with_other_desktop() {
    let reg = FocusRegistry::default();
    let desktop = Uuid::new_v4();
    let mobile = Uuid::new_v4();
    reg.set(desktop, Some("s1".into()), true, true, StreamFilter::All);

    let mk = |ok: bool, interrupted: bool| EventEnvelope {
        seq: 1,
        ts: 0,
        session_id: Some("s1".into()),
        event: Event::TurnFinished {
            turn_id: "t1".into(),
            ok,
            interrupted,
            error: None,
            duration_ms: 1,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
            suppress_notify: false,
            git_base_sha: None,
            git_head_sha: None,
            unseen_steers: Vec::new(),
        },
    };

    let mut env_ok = mk(true, false);
    reg.apply_suppress_notify(mobile, &mut env_ok);
    assert!(matches!(
        env_ok.event,
        Event::TurnFinished {
            suppress_notify: true,
            ..
        }
    ));

    let mut env_self = mk(true, false);
    reg.apply_suppress_notify(desktop, &mut env_self);
    assert!(matches!(
        env_self.event,
        Event::TurnFinished {
            suppress_notify: false,
            ..
        }
    ));

    let mut env_err = mk(false, false);
    reg.apply_suppress_notify(mobile, &mut env_err);
    let mut env_int = mk(true, true);
    reg.apply_suppress_notify(mobile, &mut env_int);
    assert!(matches!(
        env_err.event,
        Event::TurnFinished {
            suppress_notify: false,
            ..
        }
    ));
    assert!(matches!(
        env_int.event,
        Event::TurnFinished {
            suppress_notify: false,
            ..
        }
    ));

    let desktop2 = Uuid::new_v4();
    reg.set(desktop2, Some("s1".into()), true, true, StreamFilter::All);
    let mut env_desktop = mk(true, false);
    reg.apply_suppress_notify(desktop2, &mut env_desktop);
    assert!(matches!(
        env_desktop.event,
        Event::TurnFinished {
            suppress_notify: false,
            ..
        }
    ));
}

#[test]
fn register_conn_supersedes_focus_evicts_oldest_zombie_and_blocks_confirmed_resurrection() {
    let reg = FocusRegistry::default();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let r1 = reg.register_conn(c1, "link-a").expect("c1 registered");
    assert!(reg.set_for_link(
        c1,
        "link-a",
        Some("s1".into()),
        true,
        true,
        StreamFilter::Session {
            session_id: "s1".into()
        }
    ));
    let r2 = reg.register_conn(c2, "link-a").expect("c2 registered");
    assert!(!reg.should_skip_body_stream(c1, Some("s1")));
    reg.confirm_takeover(c2, "link-a");
    assert!(reg.should_skip_body_stream(c1, Some("s1")));
    assert!(reg.should_skip_body_stream(c1, Some("s2")));
    assert!(!reg.is_watching_session(c1, Some("s1")));
    assert!(
        !reg.set_for_link(
            c1,
            "link-a",
            Some("s1".into()),
            true,
            true,
            StreamFilter::All
        ),
        "被取代连接重发 SetFocus 必须返回 false"
    );
    assert!(Arc::ptr_eq(&r1.inflight, &r2.inflight));
    assert!(Arc::ptr_eq(&r1.emergency_inflight, &r2.emergency_inflight));
    assert!(Arc::ptr_eq(&r1.heavy_inflight, &r2.heavy_inflight));
    let r_other = reg
        .register_conn(Uuid::new_v4(), "link-b")
        .expect("link-b registered");
    assert!(!Arc::ptr_eq(&r1.heavy_inflight, &r_other.heavy_inflight));

    // 第 2 条连接确认接管后，再连满 MAX_CONNS_PER_LINK，第 5 条新连接自动淘汰最老僵尸 c1 而非拒连。
    reg.confirm_takeover(c2, "link-a");
    let mut extra = vec![c1, c2];
    while extra.len() < MAX_CONNS_PER_LINK {
        let cid = Uuid::new_v4();
        assert!(reg.register_conn(cid, "link-a").is_some());
        reg.confirm_takeover(cid, "link-a");
        extra.push(cid);
    }
    let c5 = Uuid::new_v4();
    let r5 = reg
        .register_conn(c5, "link-a")
        .expect("第 5 条合法重连应淘汰最老僵尸并成功注册");
    assert!(*r1.evict_rx.borrow(), "最老僵尸连接 c1 必须收到淘汰信号");
    assert!(!*r5.evict_rx.borrow());
    reg.confirm_takeover(c5, "link-a");

    // 确认接管的新连接断开后，更旧的已取代连接仍不得复活焦点。
    reg.remove(c5);
    assert!(!reg.set_for_link(
        c2,
        "link-a",
        Some("s1".into()),
        true,
        true,
        StreamFilter::All
    ));
    // 已被淘汰的 c1 再次 remove 必须幂等，不破坏配额计数。
    reg.remove(c1);
    for cid in extra.into_iter().skip(1) {
        reg.remove(cid);
    }
    assert!(reg.register_conn(Uuid::new_v4(), "link-a").is_some());
}

#[test]
fn aborted_unconfirmed_probe_restores_surviving_connection_focus_without_poisoning() {
    let reg = FocusRegistry::default();
    let live = Uuid::new_v4();
    let probe = Uuid::new_v4();
    let mobile = Uuid::new_v4();

    reg.register_conn(live, "desktop-1").expect("live");
    reg.register_conn(mobile, "mobile-1").expect("mobile");
    assert!(reg.set_for_link(
        live,
        "desktop-1",
        Some("s1".into()),
        true,
        true,
        StreamFilter::Session {
            session_id: "s1".into(),
        },
    ));
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 唤醒探活连接仅完成 Hello/Welcome 注册，尚未接管便被客户端取消断开。
    reg.register_conn(probe, "desktop-1").expect("probe");
    assert!(!reg.should_skip_body_stream(live, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));
    reg.remove(probe);

    // 探测取消前后，活动连接的焦点和后续设置能力保持不变。
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
    assert!(!reg.should_skip_body_stream(live, Some("s1")));
    assert!(reg.should_skip_body_stream(live, Some("s2")));
    assert!(reg.set_for_link(
        live,
        "desktop-1",
        Some("s2".into()),
        true,
        true,
        StreamFilter::Session {
            session_id: "s2".into(),
        },
    ));
    assert!(reg.is_watching_session(live, Some("s2")));
}

#[test]
fn evicted_conn_set_for_link_cannot_resurrect_focus_or_double_decrement_quota() {
    let reg = FocusRegistry::default();
    let mut conns = Vec::new();
    for _ in 0..MAX_CONNS_PER_LINK {
        let cid = Uuid::new_v4();
        assert!(reg.register_conn(cid, "link-evict").is_some());
        reg.confirm_takeover(cid, "link-evict");
        conns.push(cid);
    }
    let victim = conns[0];
    let latest = Uuid::new_v4();
    assert!(reg.register_conn(latest, "link-evict").is_some());
    assert!(reg.set_for_link(
        latest,
        "link-evict",
        Some("s-live".into()),
        true,
        true,
        StreamFilter::All
    ));

    // 已淘汰连接并发调用 set_for_link 必须返回 false，不得劫持 latest 焦点，也不得重新写入 conn_meta。
    assert!(!reg.set_for_link(
        victim,
        "link-evict",
        Some("s-hijack".into()),
        true,
        true,
        StreamFilter::All
    ));
    assert!(reg.has_other_desktop_viewing(Uuid::new_v4(), Some("s-live")));
    assert!(!reg.has_other_desktop_viewing(Uuid::new_v4(), Some("s-hijack")));

    // 后续已淘汰连接退出调 remove 必须幂等，不把 active_conns 双减。
    reg.remove(victim);
    let active = crate::util::lock_unpoisoned(&reg.inner)
        .link_quotas
        .get("link-evict")
        .map_or(0, |q| q.active_conns);
    assert_eq!(active, MAX_CONNS_PER_LINK);
}
