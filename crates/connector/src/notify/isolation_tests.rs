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
