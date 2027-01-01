//! 通知引擎高水位防反杀、正向跳号/瞬断续传对账、汇总槽自动撤回与 `slot_gen` 隔离回归测试。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, Command, DecisionActor, Event, Reply};

use crate::conn::ConnectionProfile;
use crate::pool::HubPool;
use crate::traits::ConnectionState;

use super::reconcile_tests::{
    approval_req, connected, question_req, recv_note, shutdown_consumer, spawn_consumer,
};
use super::tests::{approval, env, finish, question, session};
use super::{NotifyEngine, NotifyTargetKind};

#[test]
fn catchup_frames_below_reconciled_seq_never_kill_reconciled_notifications_or_deferred() {
    let n = NotifyEngine::new();
    n.on_connected("h1", 50);

    // 补齐期间异步 ListPending 在水位 50 发现 1 条待决审批与 1 条异步提问。
    let ap = approval_req("a-hi", "s1", "Bash", 40);
    let mut dq = question_req("q-hi", "s1", 45);
    dq.deferred = true;
    let (ap_notice, _) = n.reconcile_pending_notice("h1", Some(50), None, &[ap], &[dq]);
    let ap_notice = ap_notice.expect("应产出对账汇总");
    let summary_target = ap_notice.payload.target.expect("汇总目标");
    let summary_keys = ap_notice.summary_keys.expect("汇总请求键");
    let (summary_id, _) = n
        .register_summary_target(summary_target, summary_keys)
        .expect("应登记可见汇总槽");
    let (direct_ap_id, _) = n
        .register_sent_target(
            super::NotifyTarget::new(
                "h1",
                Some("s1"),
                NotifyTargetKind::Approval,
                None,
                Some("a-hi"),
            )
            .expect("target"),
        )
        .expect("id");

    // 历史补齐帧（seq <= 50）携带旧回合失败、归档与已读，绝不得反杀高水位通知或清除 q-hi 异步提问。
    let old_fail = env(20, Some(" s1 "), finish("t-old", false, false, None));
    assert!(
        n.process_envelope("h1", &old_fail).1.is_empty(),
        "seq <= reconciled_seq 的旧 TurnFinished 不得误撤高水位通知"
    );
    let mut old_arch = session(" s1 ", "旧会话", None);
    old_arch.archived = true;
    assert!(
        n.process_envelope(
            "h1",
            &env(
                25,
                Some(" s1 "),
                Event::SessionUpdated {
                    session: Box::new(old_arch),
                },
            ),
        )
        .1
        .is_empty(),
        "seq <= reconciled_seq 的旧归档帧不得误撤高水位通知"
    );

    // 但按精确 request_id 匹配的 ApprovalResolved 在 seq <= 50 时仍必须放行撤回。
    let resolved_ids = n
        .process_envelope(
            "h1",
            &env(
                30,
                Some(" s1 "),
                Event::ApprovalResolved {
                    approval_id: "a-hi".into(),
                    decision: ApprovalDecision::Allow,
                },
            ),
        )
        .1;
    assert_eq!(resolved_ids, vec![direct_ap_id]);

    // 补齐推进至 50 后，q-hi 仍留在 active_deferred_questions，因此 seq=51 正常完工被抑制（不覆写提问）。
    let _ = n.process_envelope("h1", &env(50, None, Event::BgTasksChanged));
    let (done_suppressed, _) = n.process_envelope(
        "h1",
        &env(51, Some(" s1 "), finish("t-live", true, false, None)),
    );
    assert!(
        done_suppressed.is_empty(),
        "历史补齐旧失败帧不得清除高水位 ListPending 写入的异步提问"
    );

    // 解决 q-hi 后汇总槽全部关联请求归零，自动撤回 summary_id。
    let dismissed = n
        .process_envelope(
            "h1",
            &env(
                52,
                Some(" s1 "),
                Event::QuestionResolved {
                    question_id: "q-hi".into(),
                    answer: "ok".into(),
                    resolved_by: DecisionActor::Human,
                },
            ),
        )
        .1;
    assert_eq!(dismissed, vec![summary_id]);
}

#[test]
fn hub_summary_auto_dismisses_when_tracked_keys_resolve_or_vanish_in_reconcile() {
    let n = NotifyEngine::new();
    n.on_connected("h1", 10);
    let _ = n.process_envelope(
        "h1",
        &env(2, Some("s1"), approval("a1", "s1", "Bash", None)),
    );
    let _ = n.process_envelope(
        "h1",
        &env(3, Some("s2"), question("q1", "s2", false, false)),
    );
    let (notices, _) = n.process_envelope_notices("h1", &env(10, None, Event::BgTasksChanged));
    assert_eq!(notices.len(), 1);
    let summary_target = notices[0].payload.target.clone().expect("汇总目标");
    assert!(summary_target.session_id.is_none());
    let summary_keys = notices[0].summary_keys.clone().expect("汇总请求键");
    let (summary_id, _) = n
        .register_summary_target(summary_target.clone(), summary_keys)
        .expect("应登记可见汇总槽");

    // 空 session_id 单条决策槽绝不能与 hub_summary 槽冲突或将其覆盖。
    let unknown_session_ap = super::NotifyTarget::new(
        "h1",
        None,
        NotifyTargetKind::Approval,
        None,
        Some("a-no-sid"),
    )
    .expect("target");
    let (unknown_id, _) = n
        .register_sent_target(unknown_session_ap)
        .expect("unknown_id");
    assert_ne!(
        unknown_id, summary_id,
        "空 session_id 单条决策绝不得与 hub_summary 槽冲突"
    );

    // 仅解决第 1 条（a1）时汇总槽必须保留。
    let after_one = n
        .process_envelope(
            "h1",
            &env(
                11,
                Some("s1"),
                Event::ApprovalResolved {
                    approval_id: "a1".into(),
                    decision: ApprovalDecision::Allow,
                },
            ),
        )
        .1;
    assert!(after_one.is_empty(), "尚有未决项 q1 时不得提前撤回汇总槽");

    // 即使存在其他会话的新待决请求 q-other，对账确认 q1 已消失后，旧汇总槽仍须自动撤回。
    let other_q = question_req("q-other", "s3", 12);
    let (_, stale_ids) = n.reconcile_pending("h1", Some(12), &[], &[other_q]);
    assert_eq!(
        stale_ids,
        vec![summary_id],
        "汇总槽关联的 a1/q1 全解后即使另有新请求也必须撤回旧汇总槽"
    );

    // 当汇总关联请求已全部解决（过滤后为空）时，register_summary_target 必须返回 None 跳过登记。
    let stale_keys = std::collections::HashMap::from([((Some("s1".into()), "a1".into()), false)]);
    assert!(
        n.register_summary_target(summary_target, stale_keys)
            .is_none(),
        "过滤后 summary_keys 为空必须跳过登记为可见汇总槽"
    );
}

#[tokio::test]
async fn forward_jump_and_transient_reconnect_respawn_unfinished_list_pending() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut rpc_rx = pool.insert_test_slot("h-jump", connected(10));
    let engine = Arc::new(NotifyEngine::new());
    let (mut seen_rx, task) = spawn_consumer(&pool, &engine).await;

    pool.send_test_state("h-jump", connected(10));
    pool.send_test_stream_lagged("h-jump", 20);
    let mut first = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("第 1 轮 ListPending")
        .expect("rpc");
    assert!(matches!(first.command, Command::ListPending));

    // 同库正向跳号（无感切链 Connected(30)）：中止第 1 轮并立即重发第 2 轮 ListPending，绝不吞掉对账。
    pool.send_test_state("h-jump", connected(30));
    tokio::time::timeout(Duration::from_secs(1), first.reply_tx.closed())
        .await
        .expect("正向跳号应中止旧在途对账");
    let mut second = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("正向跳号后应重发 ListPending")
        .expect("rpc");
    assert!(matches!(second.command, Command::ListPending));

    // 瞬断重连（Reconnecting -> Connected(30)）：中止第 2 轮并在连回后重发第 3 轮 ListPending。
    pool.send_test_state("h-jump", ConnectionState::Reconnecting { attempt: 1 });
    tokio::time::timeout(Duration::from_secs(1), second.reply_tx.closed())
        .await
        .expect("断线应中止在途对账");
    pool.send_test_state("h-jump", connected(30));
    let third = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("重连恢复后应自动续做未完成的 ListPending")
        .expect("rpc");
    let _ = third.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: vec![approval_req("a-ok", "s1", "Edit", 30)],
        questions: Vec::new(),
    }));
    let got = recv_note(&mut seen_rx, "应收到最终对账通知").await;
    assert_eq!(got.body, "等待审批：Edit");

    // 对账成功后再次瞬断重连不得重复发起多余 ListPending。
    pool.send_test_state("h-jump", ConnectionState::Reconnecting { attempt: 1 });
    pool.send_test_state("h-jump", connected(30));
    pool.send_test_envelope(
        "h-jump",
        31,
        Some("s1"),
        finish("t-after", true, false, None),
    );
    let done = recv_note(&mut seen_rx, "同步栅栏").await;
    assert_eq!(done.body, "已完成");
    assert!(rpc_rx.try_recv().is_err(), "已完成的对账不得重复发起");

    shutdown_consumer(pool, &["h-jump"], task).await;
}

#[tokio::test]
async fn lagged_skips_eager_catchup_drain_for_online_hub_and_isolates_slot_gen() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut rpc_rx = pool.insert_test_slot("h-online", connected(10));
    let old_gen = pool.active_slot_gen("h-online").expect("gen");
    let engine = Arc::new(NotifyEngine::new());
    let (mut seen_rx, task) = spawn_consumer(&pool, &engine).await;

    // 1. 在线 Hub 处于补齐窗口且已见 1 条审批，触发真实广播 Lagged 时不得前置 drain 导致重复通知。
    pool.send_test_state("h-online", connected(10));
    pool.send_test_envelope(
        "h-online",
        5,
        Some("s1"),
        approval("a-once", "s1", "Read", None),
    );
    pool.broadcast_test_lag("h-online");
    let rpc = tokio::time::timeout(Duration::from_secs(2), rpc_rx.recv())
        .await
        .expect("在线 Hub Lagged 应发起 ListPending")
        .expect("rpc");
    // 在 ListPending 返回前不应有任何前置汇总通知提前发出。
    assert!(
        seen_rx.try_recv().is_err(),
        "在线待对账 Hub 应跳过前置 drain"
    );
    let _ = rpc.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: vec![approval_req("a-once", "s1", "Read", 5)],
        questions: Vec::new(),
    }));
    let single = recv_note(&mut seen_rx, "应仅由 ListPending 产出单条丰富通知").await;
    assert_eq!(single.body, "等待审批：Read");
    assert!(seen_rx.try_recv().is_err(), "不得产生重复汇总通知");

    // 2. 删除并立即同 hub_id 重配新槽位：旧 slot_gen 滞留帧不得产出幽灵通知或破坏新槽位。
    pool.remove_test_slot("h-online");
    let _new_rx = pool.insert_test_slot("h-online", connected(1));
    let new_gen = pool.active_slot_gen("h-online").expect("new gen");
    assert_ne!(old_gen, new_gen);

    pool.send_test_envelope_with_gen(
        "h-online",
        old_gen,
        12,
        Some("s-old"),
        finish("t-ghost", true, false, None),
    );
    pool.send_test_state_with_gen(
        "h-online",
        old_gen,
        ConnectionState::Disconnected { reason: None },
    );
    pool.send_test_state_with_gen("h-online", new_gen, connected(1));
    pool.send_test_envelope_with_gen(
        "h-online",
        new_gen,
        2,
        Some("s-new"),
        finish("t-fresh", true, false, None),
    );

    let fresh = recv_note(&mut seen_rx, "仅新代际实时事件应送达").await;
    assert_eq!(
        fresh.target.as_ref().and_then(|t| t.turn_id.as_deref()),
        Some("t-fresh")
    );
    assert!(seen_rx.try_recv().is_err());

    shutdown_consumer(pool, &["h-online"], task).await;
}

#[tokio::test]
async fn list_pending_uses_completed_seq_watermark_and_lagged_tracks_reconnecting_hub() {
    use tokio::sync::mpsc;

    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let (mut rpc_rx, state_tx) = pool.insert_test_slot_with_state("h-race", connected(20));
    let (mut recon_rpc_rx, recon_state_tx) =
        pool.insert_test_slot_with_state("h-recon", ConnectionState::Reconnecting { attempt: 1 });
    let engine = Arc::new(NotifyEngine::new());
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let (dismiss_tx, mut dismiss_rx) = mpsc::unbounded_channel::<Vec<i32>>();
    let engine_for_deliver = Arc::clone(&engine);
    let task = tokio::spawn(super::run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&engine),
        move |payload, _| {
            let id = payload
                .target
                .clone()
                .and_then(|target| engine_for_deliver.register_sent_target(target).map(|r| r.0));
            let _ = seen_tx.send((payload, id));
            std::future::ready(())
        },
        move |ids| {
            let _ = dismiss_tx.send(ids);
            std::future::ready(())
        },
    ));
    tokio::task::yield_now().await;

    // 1. P1-4: StreamLagged(20) 发起 ListPending，在途期间连接水位推进至 30 且 rx 积压旧 seq=25 失败帧。
    pool.send_test_state("h-race", connected(20));
    pool.send_test_stream_lagged("h-race", 20);
    let rpc = tokio::time::timeout(Duration::from_secs(2), rpc_rx.recv())
        .await
        .expect("应发起 ListPending")
        .expect("rpc");
    assert!(matches!(rpc.command, Command::ListPending));
    // 连接状态推进至 completed_seq=30，随后返回在 seq=30 仍存活的新审批，同时塞入 seq=25 旧失败帧。
    let _ = state_tx.send((connected(30), 1));
    let _ = rpc.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: vec![approval_req("a-new", "s1", "Bash", 30)],
        questions: Vec::new(),
    }));
    let (ap_note, ap_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("应发出对账审批")
        .expect("payload");
    assert_eq!(ap_note.body, "等待审批：Bash");
    let ap_id = ap_id.expect("审批 ID");
    pool.send_test_envelope("h-race", 15, Some("s1"), finish("t-old", false, true, None));
    pool.send_test_envelope(
        "h-race",
        21,
        Some("s2"),
        finish("t-fence-1", true, false, None),
    );
    let _ = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("栅栏完工事件 1");
    assert!(
        dismiss_rx.try_recv().is_err(),
        "seq=15 <= snapshot_seq(20) 不得反杀刚对账出的 a-new 审批通知"
    );
    // 异步完成时刻 latest_seq=30 不得豁免晚于 snapshot_seq(20) 的真实结束/归档撤回。
    pool.send_test_envelope(
        "h-race",
        25,
        Some("s1"),
        finish("t-post", false, true, None),
    );
    let dismissed = tokio::time::timeout(Duration::from_secs(2), dismiss_rx.recv())
        .await
        .expect("seq=25 > snapshot_seq(20) 必须撤回")
        .expect("ids");
    assert_eq!(dismissed, vec![ap_id]);

    // 2. P1-5: RecvError::Lagged 发生时 h-recon 处于 Reconnecting，不立即发 ListPending；恢复 Connected 后自动补拉。
    pool.broadcast_test_lag("h-race");
    pool.broadcast_test_lag("h-recon");
    let lag_rpc = tokio::time::timeout(Duration::from_secs(2), rpc_rx.recv())
        .await
        .expect("在线 Hub 应立即补拉")
        .expect("rpc");
    let _ = lag_rpc.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: Vec::new(),
        questions: Vec::new(),
    }));
    assert!(
        recon_rpc_rx.try_recv().is_err(),
        "Reconnecting 中的 Hub 不应在 Lagged 瞬间发 ListPending"
    );
    let _ = recon_state_tx.send((connected(15), 1));
    pool.send_test_state("h-recon", connected(15));
    let recon_rpc = tokio::time::timeout(Duration::from_secs(2), recon_rpc_rx.recv())
        .await
        .expect("Reconnecting Hub 恢复在线后应自动补拉 ListPending")
        .expect("rpc");
    let _ = recon_rpc.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: vec![approval_req("a-recon", "s9", "Write", 15)],
        questions: Vec::new(),
    }));
    let (recon_note, _) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("应收到重连恢复后的补拉审批")
        .expect("payload");
    assert_eq!(recon_note.body, "等待审批：Write");

    shutdown_consumer(pool, &["h-race", "h-recon"], task).await;
}

#[tokio::test]
async fn db_reset_dismisses_old_cards_and_clears_relay_while_keeping_new_catchup() {
    use tokio::sync::mpsc;

    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let (_rpc_rx, state_tx) = pool.insert_test_slot_with_state("h-rst", connected(50));
    let engine = Arc::new(NotifyEngine::new());
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let (dismiss_tx, mut dismiss_rx) = mpsc::unbounded_channel::<Vec<i32>>();
    let engine_for_deliver = Arc::clone(&engine);
    let task = tokio::spawn(super::run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&engine),
        move |payload, _| {
            let id = payload
                .target
                .clone()
                .and_then(|target| engine_for_deliver.register_sent_target(target).map(|r| r.0));
            let _ = seen_tx.send((payload, id));
            std::future::ready(())
        },
        move |ids| {
            let _ = dismiss_tx.send(ids);
            std::future::ready(())
        },
    ));
    tokio::task::yield_now().await;

    pool.send_test_state("h-rst", connected(50));
    pool.send_test_envelope(
        "h-rst",
        51,
        Some("s1"),
        approval("a-old", "s1", "Bash", None),
    );
    let (_, old_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("旧库审批")
        .expect("payload");
    let old_id = old_id.expect("旧库 ID");
    // 存入一条属于旧库的待认领点击，验证 Reset 一并清空 relay。
    engine.stash_failed_emit(
        super::NotifyTarget::new(
            "h-rst",
            Some("s1"),
            NotifyTargetKind::Done,
            Some("t1"),
            None,
        )
        .expect("target"),
    );

    // 1. 直接 StateChanged 命中清库倒退 Reset(latest_seq = 5)：必须撤回旧卡片、清空 relay，且保留新 catchup_until=5。
    let _ = state_tx.send((connected(5), 1));
    pool.send_test_state("h-rst", connected(5));
    let dismissed = tokio::time::timeout(Duration::from_secs(2), dismiss_rx.recv())
        .await
        .expect("Reset 必须撤回旧库幽灵卡片")
        .expect("ids");
    assert_eq!(dismissed, vec![old_id]);
    assert!(engine.take_pending().is_none(), "Reset 必须清空旧库 relay");

    // 保留新 catchup_until=5：seq=3 旧补齐完工被抑制，seq=6 实时完工正常弹出。
    pool.send_test_envelope(
        "h-rst",
        3,
        Some("s1"),
        finish("t-catchup", true, false, None),
    );
    pool.send_test_envelope("h-rst", 6, Some("s1"), finish("t-live", true, false, None));
    let (live, live_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("新库实时通知")
        .expect("payload");
    assert_eq!(
        live.target.as_ref().and_then(|t| t.turn_id.as_deref()),
        Some("t-live")
    );
    let live_id = live_id.expect("新库 ID");

    // 2. RecvError::Lagged 命中 reconcile_connected == Reset(latest_seq = 1) 同样撤回旧卡片。
    let _ = state_tx.send((connected(1), 1));
    pool.broadcast_test_lag("h-rst");
    let dismissed_lag = tokio::time::timeout(Duration::from_secs(2), dismiss_rx.recv())
        .await
        .expect("Lagged Reset 必须撤回旧库幽灵卡片")
        .expect("ids");
    assert_eq!(dismissed_lag, vec![live_id]);

    shutdown_consumer(pool, &["h-rst"], task).await;
}
