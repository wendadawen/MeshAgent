//! v0.8.50 第二轮 `notify` 簇修复回归测试。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, CollabTurn, CollabTurnStatus, Event, Reply, SessionStatus, TurnKind,
};
use tokio::sync::mpsc;

use crate::conn::ConnectionProfile;
use crate::pool::HubPool;

use super::reconcile_tests::connected;
use super::tests::{approval, env, finish, note, question, send, session};
use super::{NotifyEngine, NotifyTarget, NotifyTargetKind, run_notify_consumer};

fn collab_turn(parent_id: &str, child_id: &str, status: CollabTurnStatus) -> CollabTurn {
    serde_json::from_value(serde_json::json!({
        "turn_id": "ct-1",
        "parent_id": parent_id,
        "child_id": child_id,
        "round": 1,
        "status": status,
        "created_at": 100,
    }))
    .expect("collab turn")
}

#[test]
fn v50_321_resync_does_not_swallow_parent_direct_done_when_child_busy() {
    let n = NotifyEngine::new();
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![
                session("p1", "主会话", None),
                session("c1", "后台子", Some("p1")),
            ],
        },
    );
    let _ = send(
        &n,
        "h1",
        1,
        Some("p1"),
        Event::TurnStarted {
            turn_id: "pt-1".into(),
            kind: TurnKind::Chat,
        },
    );
    n.on_stream_resync("h1", 5);
    let mut busy_child = session("c1", "后台子", Some("p1"));
    busy_child.status = SessionStatus::Running;
    let _ = send(
        &n,
        "h1",
        6,
        Some("c1"),
        Event::SessionUpdated {
            session: Box::new(busy_child),
        },
    );
    assert_eq!(
        send(&n, "h1", 7, Some("p1"), finish("pt-1", true, false, None)),
        vec![note("主会话", "已完成")]
    );
}

#[test]
fn v50_323_unclosed_deferred_question_suppresses_at_most_one_done_and_ignores_hidden() {
    let n = NotifyEngine::new();
    n.observe_reply("h1", &Reply::Session(Box::new(session("s1", "主", None))));
    // awaiting_parent 的隐藏异步提问不得抑制任何 Done。
    assert!(send(&n, "h1", 1, Some("s1"), question("q-hid", "s1", true, true)).is_empty());
    assert_eq!(
        send(&n, "h1", 2, Some("s1"), finish("t0", true, false, None)),
        vec![note("主", "已完成")]
    );
    // 可见未闭合异步提问：抑制紧随其后的首条 Done，但不永久静音后续回合。
    assert_eq!(
        send(
            &n,
            "h1",
            3,
            Some("s1"),
            question("q-def", "s1", false, true)
        ),
        vec![note("主", "等待回答")]
    );
    assert!(send(&n, "h1", 4, Some("s1"), finish("t1", true, false, None)).is_empty());
    assert_eq!(
        send(&n, "h1", 5, Some("s1"), finish("t2", true, false, None)),
        vec![note("主", "已完成")]
    );
}

#[test]
fn v50_147_reconciled_seq_blocks_stale_catchup_replay_and_deferred() {
    let n = NotifyEngine::new();
    n.on_connected("h1", 10);
    assert!(n.reconcile_pending("h1", Some(10), &[], &[]).0.is_none());
    assert!(send(&n, "h1", 8, Some("s1"), question("q8", "s1", false, true)).is_empty());
    let (summary, _) = n.process_envelope("h1", &env(10, None, Event::BgTasksChanged));
    assert!(summary.is_empty(), "seq <= reconciled_seq 不得回放幽灵通知");
    assert_eq!(
        send(&n, "h1", 11, Some("s1"), finish("t1", true, false, None)),
        vec![note("MeshAgent", "已完成")]
    );
}

#[test]
fn v50_148_invalidated_summary_keys_never_fall_through_to_zombie_slot() {
    let n = NotifyEngine::new();
    n.on_connected("h1", 5);
    let _ = send(&n, "h1", 2, Some("s1"), approval("a1", "s1", "Bash", None));
    let _ = send(&n, "h1", 3, Some("s2"), approval("a2", "s2", "Read", None));
    let (notices, _) = n.process_envelope_notices("h1", &env(5, None, Event::BgTasksChanged));
    let summary = notices.into_iter().next().expect("summary");
    let keys = summary.summary_keys.expect("keys");
    let target = summary.payload.target.expect("target");
    let _scope = n
        .scope_summary_keys("h1", target.kind, keys)
        .expect("scope");
    // 并发全部解决后再登记：必须返回 None 且不占用 sent_targets 槽位，杜绝 id=0 僵尸通知。
    for (seq, sid, id) in [(6, "s1", "a1"), (7, "s2", "a2")] {
        let _ = send(
            &n,
            "h1",
            seq,
            Some(sid),
            Event::ApprovalResolved {
                approval_id: id.into(),
                decision: ApprovalDecision::Allow,
            },
        );
    }
    assert!(n.register_sent_target(target).is_none());
    assert!(n.dismiss_session("h1", "s1").0.is_empty());
}

#[test]
fn v50_326_completed_seq_does_not_block_old_informational_card_dismissal() {
    let n = NotifyEngine::new();
    let (info_id, _) = n
        .register_sent_target(
            NotifyTarget::new("h1", Some("s1"), NotifyTargetKind::Done, Some("t1"), None)
                .expect("t"),
        )
        .expect("id");
    let _ = n.reconcile_pending_notice("h1", Some(20), Some(30), &[], &[]);
    let mut archived = session("s1", "旧", None);
    archived.archived = true;
    let dismissed = n
        .process_envelope(
            "h1",
            &env(
                25,
                Some("s1"),
                Event::SessionUpdated {
                    session: Box::new(archived),
                },
            ),
        )
        .1;
    assert_eq!(dismissed, vec![info_id]);
}

#[test]
fn v50_327_and_839_stream_resync_preserves_backup_until_list_pending_fails() {
    let n = NotifyEngine::new();
    n.on_connected("h1", 20);
    for i in 1..=3 {
        let _ = send(
            &n,
            "h1",
            i,
            Some("s1"),
            approval(&format!("a{i}"), "s1", "Bash", None),
        );
    }
    n.on_stream_resync("h1", 25);
    assert!(
        n.drain_catchups().is_empty(),
        "普通 drain_catchups 不提前弹出 resync 备份"
    );
    let fallback = n.drain_catchup_for_hub("h1").expect("失败回退应保留备份");
    assert_eq!(fallback.payload.body, "有 3 条待处理的审批或提问");
}

#[test]
fn v50_840_summary_merge_keeps_approval_kind_total_count_and_refreshes_on_resolve() {
    let n = NotifyEngine::new();
    let mut ap_keys = HashMap::new();
    for i in 1..=5 {
        ap_keys.insert((Some(format!("sa{i}")), format!("a{i}")), false);
    }
    let summary_ap = NotifyTarget::hub_summary("h1", NotifyTargetKind::Approval).expect("t");
    let (sid, _) = n
        .register_summary_target(summary_ap, ap_keys)
        .expect("register");
    let mut q_keys = HashMap::new();
    q_keys.insert((Some("sq1".into()), "q1".into()), true);
    q_keys.insert((Some("sq2".into()), "q2".into()), true);
    let (_scope, total, kind) = n
        .scope_summary_keys("h1", NotifyTargetKind::Question, q_keys)
        .expect("scope");
    assert_eq!(total, 7);
    assert_eq!(kind, NotifyTargetKind::Approval);
    let (reused, _) = n
        .register_sent_target(
            NotifyTarget::hub_summary("h1", NotifyTargetKind::Question).expect("t"),
        )
        .expect("reused");
    assert_eq!(reused, sid);
    // 解决 1 条审批后应返回刷新后的 6 条汇总。
    let (refreshed, dismissed) = n.process_envelope(
        "h1",
        &env(
            10,
            Some("sa1"),
            Event::ApprovalResolved {
                approval_id: "a1".into(),
                decision: ApprovalDecision::Allow,
            },
        ),
    );
    assert!(dismissed.is_empty());
    assert_eq!(refreshed[0].body, "有 6 条待处理的审批或提问");
}

#[test]
fn v50_149_turn_started_and_collab_turn_advance_last_seq_against_stale_detail() {
    let n = NotifyEngine::new();
    n.observe_reply(
        "h1",
        &Reply::Sessions {
            sessions: vec![session("p1", "主", None), session("c1", "子", Some("p1"))],
        },
    );
    let mut c_run = session("c1", "子", Some("p1"));
    c_run.status = SessionStatus::Running;
    let _ = send(
        &n,
        "h1",
        5,
        Some("c1"),
        Event::SessionUpdated {
            session: Box::new(c_run),
        },
    );
    let _ = send(
        &n,
        "h1",
        6,
        Some("c1"),
        Event::CollabTurnUpdated {
            turn: collab_turn("p1", "c1", CollabTurnStatus::Running),
        },
    );
    let _ = send(
        &n,
        "h1",
        10,
        Some("p1"),
        Event::TurnStarted {
            turn_id: "chat-1".into(),
            kind: TurnKind::Chat,
        },
    );
    // 更旧的 SessionDetail(Idle, as_of_seq=4) 不得覆清 p1.active_turn。
    let stale = Reply::SessionDetail {
        session: Box::new(session("p1", "主", None)),
        events: vec![],
        has_more: false,
        queue: vec![],
        queue_held: false,
        pending_approvals: vec![],
        pending_questions: vec![],
        stats: Some(mesh_protocol::SessionStats {
            as_of_seq: 4,
            ..Default::default()
        }),
        collab: vec![],
    };
    n.observe_reply("h1", &stale);
    assert_eq!(
        send(
            &n,
            "h1",
            11,
            Some("p1"),
            finish("chat-1", true, false, None)
        ),
        vec![note("主", "已完成")]
    );
}

#[test]
fn v50_841_and_s107_n5_eviction_protects_summary_and_quiet_hub() {
    let n = NotifyEngine::new();
    let mut keys = HashMap::new();
    for i in 0..10 {
        keys.insert((Some(format!("s{i}")), format!("a{i}")), false);
    }
    let (sum_id, _) = n
        .register_summary_target(
            NotifyTarget::hub_summary("hub-sum", NotifyTargetKind::Approval).expect("t"),
            keys,
        )
        .expect("sum");
    let (quiet_id, _) = n
        .register_sent_target(
            NotifyTarget::new(
                "hub-quiet",
                Some("sq"),
                NotifyTargetKind::Approval,
                None,
                Some("aq"),
            )
            .expect("t"),
        )
        .expect("quiet");
    for i in 0..4 {
        let (_, ev) = n
            .register_sent_target(
                NotifyTarget::new(
                    "hub-noisy",
                    Some(&format!("sn{i}")),
                    NotifyTargetKind::Approval,
                    None,
                    Some(&format!("an{i}")),
                )
                .expect("t"),
            )
            .expect("noisy");
        assert!(!ev.contains(&sum_id));
        assert!(!ev.contains(&quiet_id));
    }
}

#[test]
fn v50_842_v50_844_v50_845_and_s107_n1_n2_n3_n7() {
    // N2: sanitize_id 拒绝 Unicode BiDi / 零宽格式符
    assert!(
        NotifyTarget::new(
            "hub\u{202e}1",
            Some("s1"),
            NotifyTargetKind::Done,
            None,
            None
        )
        .is_none()
    );
    assert!(
        NotifyTarget::new("h1", Some("s\u{200b}1"), NotifyTargetKind::Done, None, None).is_some()
            && NotifyTarget::new("h1", Some("s\u{200b}1"), NotifyTargetKind::Done, None, None)
                .and_then(|t| t.session_id)
                .is_none()
    );

    let n = NotifyEngine::new();
    // N1: title/body 剥离控制符、ANSI 与 BiDi 并限制长度
    let evil_title = format!("Hi\r\n\x1b[31m\u{202e}{}", "A".repeat(300));
    n.observe_reply(
        "h1",
        &Reply::Session(Box::new(session("s1", &evil_title, None))),
    );
    let got = send(
        &n,
        "h1",
        1,
        Some("s1"),
        approval("a-evil", "s1", "Tool\x07\u{202e}X", None),
    );
    assert!(
        !got[0].0.contains('\r')
            && !got[0].0.contains('\u{202e}')
            && got[0].0.chars().count() <= 120
    );
    assert!(!got[0].1.contains('\x07') && !got[0].1.contains('\u{202e}'));

    // N3: 空白 request.id 不得弹窗
    assert!(send(&n, "h1", 2, Some("s1"), approval("   ", "s1", "Bash", None)).is_empty());

    // V50-842 / N6: 缺失 session_id 的 ApprovalResolved 不得跨会话误撤或屏蔽
    let (id_a, _) = n
        .register_sent_target(
            NotifyTarget::new(
                "h2",
                Some("s1"),
                NotifyTargetKind::Approval,
                None,
                Some("1"),
            )
            .expect("t"),
        )
        .expect("id_a");
    let _ = send(
        &n,
        "h2",
        1,
        None,
        Event::ApprovalResolved {
            approval_id: "1".into(),
            decision: ApprovalDecision::Allow,
        },
    );
    assert_eq!(
        n.dismiss_session("h2", "s1").0,
        vec![id_a],
        "不得跨会话误撤 s1"
    );
    assert_eq!(
        send(&n, "h2", 2, Some("s3"), approval("1", "s3", "Bash", None)).len(),
        1,
        "不得永久屏蔽 s3 同号审批"
    );

    // V50-844: 实时 TurnFinished(ok=true) 撤回非异步阻塞提问
    let (q_notes, _) = n.process_envelope(
        "h3",
        &env(1, Some("s1"), question("q-blk", "s1", false, false)),
    );
    let q_id = n
        .register_sent_target(q_notes[0].target.clone().expect("t"))
        .expect("q_id")
        .0;
    let dismissed = n
        .process_envelope("h3", &env(2, Some("s1"), finish("t1", true, false, None)))
        .1;
    assert_eq!(dismissed, vec![q_id]);

    // V50-845: 已归档会话不弹实时审批/失败通知
    let mut arch = session("sa", "已归档", None);
    arch.archived = true;
    n.observe_reply("h4", &Reply::Session(Box::new(arch)));
    assert!(
        send(
            &n,
            "h4",
            1,
            Some("sa"),
            approval("a-arch", "sa", "Bash", None)
        )
        .is_empty()
    );
    assert!(
        send(
            &n,
            "h4",
            2,
            Some("sa"),
            finish("t-arch", false, false, Some("err"))
        )
        .is_empty()
    );

    // N7 (q-esc): 跨重连上报的异步提问在补齐窗口内保留 deferred 属性
    let _ = send(&n, "h5", 1, Some("c1"), question("q-esc", "c1", true, true));
    n.on_connected("h5", 10);
    let _ = send(
        &n,
        "h5",
        2,
        Some("c1"),
        Event::RequestEscalated {
            request_id: "q-esc".into(),
        },
    );
    let _ = send(&n, "h5", 3, Some("c1"), finish("ct1", true, false, None));
    let (sum, _) = n.process_envelope("h5", &env(10, None, Event::BgTasksChanged));
    assert_eq!(sum.len(), 1);
    assert_eq!(sum[0].body, "有 1 条待处理的审批或提问");
}

#[tokio::test(start_paused = true)]
async fn s107_n4_seq_zero_events_do_not_starve_catchup_quiet_timeout() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let _rpc_rx = pool.insert_test_slot("h-n4", connected(20));
    let engine = Arc::new(NotifyEngine::new());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&engine),
        move |p, _| {
            let _ = tx.send(p);
            std::future::ready(())
        },
        |_| std::future::ready(()),
    ));
    tokio::task::yield_now().await;
    pool.send_test_state("h-n4", connected(20));
    pool.send_test_envelope("h-n4", 11, Some("s1"), approval("a1", "s1", "Bash", None));
    for _ in 0..5 {
        tokio::time::advance(Duration::from_millis(1000)).await;
        pool.send_test_envelope("h-n4", 0, Some("s1"), Event::BgTasksChanged);
        tokio::task::yield_now().await;
    }
    let got = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("seq=0 不得饿死补齐静默超时")
        .expect("payload");
    assert_eq!(got.body, "有 1 条待处理的审批或提问");
    pool.remove_test_slot("h-n4");
    drop(pool);
    let _ = task.await;
}

#[tokio::test(start_paused = true)]
async fn list_pending_failure_without_fallback_rearms_catchup_deadline() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut rpc_rx = pool.insert_test_slot("h-rearm", connected(10));
    let engine = Arc::new(NotifyEngine::new());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&engine),
        move |p, _| {
            let _ = tx.send(p);
            std::future::ready(())
        },
        |_| std::future::ready(()),
    ));
    tokio::task::yield_now().await;
    pool.send_test_state("h-rearm", connected(10));
    pool.send_test_envelope("h-rearm", 10, None, Event::BgTasksChanged);
    tokio::task::yield_now().await;

    // 触发待对账与正向跳号（无待发 fallback 摘要），使 ListPending 在途并开启 catchup_until=50。
    pool.send_test_stream_lagged("h-rearm", 20);
    let _first = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("首次 ListPending")
        .expect("rpc");
    pool.send_test_state("h-rearm", connected(50));
    let second = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("跳号后重发 ListPending")
        .expect("rpc");
    assert!(engine.has_active_catchup("h-rearm"));

    // 先推进超过 2s 静默窗口：catchup_sleep 触发但因 ListPending 仍在途被跳过并移除了定时项。
    tokio::time::advance(Duration::from_millis(2500)).await;
    tokio::task::yield_now().await;
    assert!(engine.has_active_catchup("h-rearm"));

    // 让 ListPending 失败且无 fallback 摘要：必须重新武装静默超时定时，避免 catchup_until 永久卡死。
    let _ = second
        .reply_tx
        .send(Err(crate::traits::ConnectorError::Transport("boom".into())));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(2500)).await;
    tokio::task::yield_now().await;
    assert!(
        !engine.has_active_catchup("h-rearm"),
        "ListPending 失败且无 fallback 时必须重武装并收敛 catchup_until"
    );

    // 确认退出补齐抑制后，低于旧目标序号 50 的实时完工事件也能正常推送。
    pool.send_test_envelope(
        "h-rearm",
        25,
        Some("s1"),
        finish("t-live", true, false, None),
    );
    let got = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("退出补齐窗口后应立即推送实时通知")
        .expect("payload");
    assert_eq!(got.body, "已完成");

    pool.remove_test_slot("h-rearm");
    drop(pool);
    let _ = task.await;
}
