//! 多 Hub 溢出隔离、非汇总防幽灵弹窗与 `dismiss_session` 汇总原地刷新回归测试。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, Command, Event, Reply};

use crate::conn::ConnectionProfile;
use crate::pool::HubPool;

use super::reconcile_tests::{connected, recv_note, shutdown_consumer, spawn_consumer};
use super::tests::{env, finish, session};
use super::{NotifyEngine, NotifyTarget, NotifyTargetKind};

#[tokio::test]
async fn single_hub_overflow_never_infects_healthy_hub_or_swallows_notices() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut noisy_rpc_rx = pool.insert_test_slot("h-noisy", connected(1));
    let mut quiet_rpc_rx = pool.insert_test_slot("h-quiet", connected(1));
    let engine = Arc::new(NotifyEngine::new());
    let (mut seen_rx, task) = spawn_consumer(&pool, &engine).await;

    pool.send_test_state("h-noisy", connected(1));
    pool.send_test_state("h-quiet", connected(1));
    // 让健康 Hub 推进过一次真实事件（last_seen_seq = 2），再发送尚未消费的 seq=3/4 完工与失败事件。
    pool.send_test_envelope(
        "h-quiet",
        2,
        Some("s-q"),
        finish("t-init", true, false, None),
    );
    assert_eq!(
        recv_note(&mut seen_rx, "健康 Hub 初始通知").await.body,
        "已完成"
    );

    // 先把健康 Hub 的可靠通知推入队列，再让 noisy Hub 溢出 EventBus。
    pool.send_test_envelope(
        "h-quiet",
        3,
        Some("s-q"),
        finish("t-done", true, false, None),
    );
    pool.send_test_envelope(
        "h-quiet",
        4,
        Some("s-q"),
        finish("t-fail", false, false, Some("err")),
    );
    pool.broadcast_test_lag("h-noisy");

    // noisy 必须触发 ListPending；健康 Hub 绝不得收到 ListPending，也不得开启 catchup_until 吞掉 t-done/t-fail。
    let noisy_rpc = tokio::time::timeout(Duration::from_secs(2), noisy_rpc_rx.recv())
        .await
        .expect("溢出 Hub 应发起 ListPending")
        .expect("rpc");
    assert!(matches!(noisy_rpc.command, Command::ListPending));
    let _ = noisy_rpc.reply_tx.send(Ok(Reply::Pending {
        active_turns: None,
        approvals: Vec::new(),
        questions: Vec::new(),
    }));

    let done = recv_note(&mut seen_rx, "健康 Hub 的完成通知不得被吞掉").await;
    assert_eq!(done.body, "已完成");
    assert_eq!(
        done.target.as_ref().and_then(|t| t.turn_id.as_deref()),
        Some("t-done")
    );
    let failed = recv_note(&mut seen_rx, "健康 Hub 的出错通知不得被吞掉").await;
    assert!(failed.body.starts_with("出错："));
    assert_eq!(
        failed.target.as_ref().and_then(|t| t.turn_id.as_deref()),
        Some("t-fail")
    );
    assert!(
        quiet_rpc_rx.try_recv().is_err(),
        "健康 Hub 不得被溢出 Hub 传染触发 ListPending"
    );
    assert!(!engine.has_active_catchup("h-quiet"));

    shutdown_consumer(pool, &["h-noisy", "h-quiet"], task).await;
}

#[test]
fn non_summary_register_blocks_resolved_or_archived_and_dismiss_refreshes_summary() {
    let n = NotifyEngine::new();
    let mut arch = session("s-arch", "已归档", None);
    arch.archived = true;
    n.observe_reply("h1", &Reply::Session(Box::new(arch)));
    assert!(
        n.register_sent_target(
            NotifyTarget::new(
                "h1",
                Some("s-arch"),
                NotifyTargetKind::Approval,
                None,
                Some("a-arch"),
            )
            .expect("target"),
        )
        .is_none(),
        "已归档会话不得登记幽灵通知"
    );

    let _ = n.process_envelope(
        "h1",
        &env(
            1,
            Some("s-live"),
            Event::ApprovalResolved {
                approval_id: "a-done".into(),
                decision: ApprovalDecision::Allow,
            },
        ),
    );
    assert!(
        n.register_sent_target(
            NotifyTarget::new(
                "h1",
                Some("s-live"),
                NotifyTargetKind::Approval,
                None,
                Some("a-done"),
            )
            .expect("target"),
        )
        .is_none(),
        "已解决审批不得登记幽灵通知"
    );

    // 合并两类请求时保留审批优先级和原槽，解决一条后只更新计数。
    let approvals = (1..=5)
        .map(|i| ((Some("s-a".into()), format!("a{i}")), false))
        .collect();
    let (sum_id, _) = n
        .register_summary_target(
            NotifyTarget::hub_summary("h1", NotifyTargetKind::Approval).expect("审批汇总"),
            approvals,
        )
        .expect("登记汇总");
    let questions = HashMap::from([
        ((Some("s-q".into()), "q1".into()), true),
        ((Some("s-a".into()), "q2".into()), true),
    ]);
    let (_scope, total, kind) = n
        .scope_summary_keys("h1", NotifyTargetKind::Question, questions)
        .expect("合并提问");
    assert_eq!((total, kind), (7, NotifyTargetKind::Approval));
    let (reused, _) = n
        .register_sent_target(
            NotifyTarget::hub_summary("h1", NotifyTargetKind::Question).expect("提问汇总"),
        )
        .expect("复用汇总");
    assert_eq!(reused, sum_id);
    let (refreshed, dismissed) = n.process_envelope(
        "h1",
        &env(
            10,
            Some("s-a"),
            Event::ApprovalResolved {
                approval_id: "a1".into(),
                decision: ApprovalDecision::Allow,
            },
        ),
    );
    assert!(dismissed.is_empty());
    assert_eq!(refreshed[0].body, "有 6 条待处理的审批或提问");

    // 打开审批会话后只剩另一会话的一条提问。
    let (dismiss_ids, refreshed) = n.dismiss_session("h1", "s-a");
    assert!(dismiss_ids.is_empty());
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].0, sum_id);
    assert_eq!(refreshed[0].1.body, "有 1 条待处理的审批或提问");
    assert_eq!(
        refreshed[0].1.target.as_ref().map(|t| t.kind),
        Some(NotifyTargetKind::Question)
    );
    let (final_dismiss, final_refresh) = n.dismiss_session("h1", "s-q");
    assert_eq!(final_dismiss, vec![sum_id]);
    assert!(final_refresh.is_empty());
}

#[tokio::test(start_paused = true)]
async fn pending_response_before_older_finish() {
    use super::reconcile_tests::approval_req;
    use super::tests::approval;
    use tokio::sync::{Notify, mpsc};
    use tokio::time::timeout;
    let max = Duration::from_secs(2);
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
    let mut r = pool.insert_test_slot("h", connected(20));
    let n = Arc::new(NotifyEngine::new());
    let (shown, mut seen) = mpsc::unbounded_channel();
    let (removed, mut gone) = mpsc::unbounded_channel();
    let e = n.clone();
    let gate = Arc::new(Notify::new());
    let hold = gate.clone();
    let task = tokio::spawn(super::run_notify_consumer(
        pool.clone(),
        e.clone(),
        move |p, _| {
            let hold = hold.clone();
            let t = p.target.unwrap();
            let first = t.session_id.as_deref() == Some("block");
            let id = e.register_sent_target(t.clone()).unwrap().0;
            shown.send((id, t.request_id)).unwrap();
            async move {
                if first {
                    hold.notified().await;
                }
            }
        },
        move |ids| {
            removed.send(ids).unwrap();
            std::future::ready(())
        },
    ));
    tokio::task::yield_now().await;
    pool.send_test_state("h", connected(20));
    pool.send_test_stream_lagged("h", 20);
    let rpc = timeout(max, r.recv()).await.unwrap().unwrap();
    pool.send_test_envelope("h", 21, Some("block"), finish("block", true, false, None));
    let _ = timeout(max, seen.recv()).await.unwrap().unwrap();
    pool.send_test_envelope("h", 25, Some("s"), finish("old", false, true, None));
    pool.send_test_envelope(
        "h",
        26,
        Some("s"),
        Event::TurnStarted {
            turn_id: "new".into(),
            kind: mesh_protocol::TurnKind::Chat,
        },
    );
    pool.send_test_envelope("h", 30, Some("s"), approval("ap", "s", "Read", None));
    rpc.reply_tx
        .send(Ok(Reply::Pending {
            active_turns: Some(HashMap::from([("s".into(), "new".into())])),
            approvals: vec![approval_req("ap", "s", "Read", 30)],
            questions: vec![],
        }))
        .unwrap();
    tokio::task::yield_now().await;
    gate.notify_one();
    let (id, req) = timeout(max, seen.recv()).await.unwrap().unwrap();
    assert_eq!(req.as_deref(), Some("ap"));
    pool.send_test_envelope("h", 31, Some("fence"), finish("end", true, false, None));
    let (_, rid) = timeout(max, seen.recv()).await.unwrap().unwrap();
    assert!(rid.is_none());
    assert!(seen.try_recv().is_err());
    assert!(gone.try_recv().is_err());
    // 新轮真正结束时按同一请求身份撤回，不能为了保护新审批而永久保留。
    pool.send_test_envelope("h", 32, Some("s"), finish("new", false, true, None));
    assert_eq!(timeout(max, gone.recv()).await.unwrap().unwrap(), vec![id]);
    assert!(n.dismiss_session("h", "s").0.is_empty());
    shutdown_consumer(pool, &["h"], task).await;
}

#[tokio::test(start_paused = true)]
async fn switch_hub_stale_pending() {
    use super::tests::approval;
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Mobile));
    let _initial = pool.insert_test_slot("h", connected(1));
    let n = Arc::new(NotifyEngine::new());
    let (mut rx, task) = spawn_consumer(&pool, &n).await;
    pool.send_test_state("h", connected(1));
    pool.send_test_envelope("h", 2, Some("s"), approval("a", "s", "Read", None));
    let notice = recv_note(&mut rx, "首条审批").await;
    let _ = n.register_sent_target(notice.target.unwrap()).unwrap();
    pool.remove_test_slot("h");
    pool.send_test_state(
        "h",
        crate::traits::ConnectionState::Disconnected { reason: None },
    );
    tokio::task::yield_now().await;
    let mut now = pool.insert_test_slot("h", connected(10));
    pool.send_test_state("h", crate::traits::ConnectionState::Connecting);
    pool.send_test_state("h", connected(10));
    n.observe_reply(
        "h",
        &Reply::Sessions {
            sessions: vec![session("s", "s", None)],
        },
    );
    let rpc = tokio::time::timeout(Duration::from_secs(1), now.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(rpc.command, Command::ListPending));
    rpc.reply_tx
        .send(Ok(Reply::Pending {
            active_turns: None,
            approvals: vec![],
            questions: vec![],
        }))
        .unwrap();
    tokio::task::yield_now().await;
    pool.send_test_envelope("h", 11, Some("fence"), finish("fence", true, false, None));
    let _ = recv_note(&mut rx, "等待消费者处理完毕").await;
    assert!(now.try_recv().is_err());
    assert!(n.dismiss_session("h", "s").0.is_empty());
    shutdown_consumer(pool, &["h"], task).await;
}

#[test]
fn parent_collab_real_order() {
    use super::tests::send;
    use mesh_protocol::{CollabTurn, SessionStatus, TurnKind};
    for idle in [false, true] {
        let n = NotifyEngine::new();
        let mut s = session("p", "主", None);
        let mut child = session("c", "子", Some("p"));
        s.status = SessionStatus::Running;
        child.status = SessionStatus::Running;
        let update = |s| Event::SessionUpdated {
            session: Box::new(s),
        };
        let chat = |id: &str| Event::TurnStarted {
            turn_id: id.into(),
            kind: TurnKind::Chat,
        };
        let ct:CollabTurn=serde_json::from_value(serde_json::json!({
            "turn_id":"child","parent_id":"p","child_id":"c","round":1,"status":"running","created_at":0
        })).unwrap();
        send(&n, "h", 1, Some("p"), update(s.clone()));
        send(&n, "h", 2, Some("p"), chat("pt1"));
        send(&n, "h", 3, Some("c"), update(child));
        send(&n, "h", 4, Some("c"), chat("child"));
        send(&n, "h", 5, Some("p"), Event::CollabTurnUpdated { turn: ct });
        let mut end = s.clone();
        end.status = SessionStatus::Idle;
        end.unread = true;
        send(&n, "h", 6, Some("p"), update(end.clone()));
        assert!(send(&n, "h", 7, Some("p"), finish("pt1", true, false, None)).is_empty());
        send(&n, "h", 8, Some("p"), update(s));
        send(&n, "h", 9, Some("p"), chat("pt2"));
        if idle {
            send(&n, "h", 10, Some("p"), update(end));
        }
        let count = send(&n, "h", 11, Some("p"), finish("pt2", true, false, None)).len();
        assert_eq!(count, 1);
    }
}

#[test]
fn gap_single_finish() {
    use super::{apply_connection_state, tests::send};
    use crate::traits::ConnectionState;
    use mesh_protocol::SessionStatus;
    use std::collections::HashSet;
    for ok in [false, true] {
        let n = NotifyEngine::new();
        let mut live = HashSet::new();
        apply_connection_state(&mut live, &n, "h1", &connected(0));
        let mut s = session("s1", "任务", None);
        s.status = SessionStatus::Running;
        let update = |s| mesh_protocol::Event::SessionUpdated {
            session: Box::new(s),
        };
        send(&n, "h1", 10, Some("s1"), update(s.clone()));
        apply_connection_state(
            &mut live,
            &n,
            "h1",
            &ConnectionState::Reconnecting { attempt: 1 },
        );
        apply_connection_state(&mut live, &n, "h1", &connected(12));
        s.status = if ok {
            SessionStatus::Idle
        } else {
            SessionStatus::Error
        };
        s.unread = true;
        send(&n, "h1", 11, Some("s1"), update(s));
        assert_eq!(
            send(&n, "h1", 12, Some("s1"), finish("t1", ok, false, None)).len(),
            1
        );
        assert!(n.drain_catchups().is_empty());
        assert_eq!(
            send(&n, "h1", 13, Some("s1"), finish("t2", ok, false, None)).len(),
            1
        );
    }
}
