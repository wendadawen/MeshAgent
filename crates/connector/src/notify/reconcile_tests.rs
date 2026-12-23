//! 待决对账代号、中止回收与补齐窗口保留回归测试。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ApprovalRequest, Command, EventEnvelope, QuestionRequest, ServerInfo};
use tokio::sync::mpsc;

use crate::conn::ConnectionProfile;
use crate::pool::HubPool;
use crate::traits::{ConnectionState, ConnectionVia};

use super::tests::finish;
use super::{NotificationPayload, NotifyEngine, apply_connection_state, run_notify_consumer};

pub(super) fn connected(latest_seq: u64) -> ConnectionState {
    ConnectionState::Connected {
        server: Box::new(ServerInfo {
            node_id: "h1".into(),
            name: "Hub".into(),
            version: "0.6.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/server.log".into(),
        }),
        link: None,
        latest_seq,
        latency_ms: Some(1),
        via: ConnectionVia::Lan,
        conn_gen: 1,
    }
}

pub(super) fn approval_req(id: &str, sid: &str, tool: &str, created_at: i64) -> ApprovalRequest {
    ApprovalRequest {
        id: id.into(),
        session_id: sid.into(),
        tool_name: tool.into(),
        summary: String::new(),
        detail: None,
        created_at,
    }
}

pub(super) fn question_req(id: &str, sid: &str, created_at: i64) -> QuestionRequest {
    QuestionRequest {
        id: id.into(),
        session_id: sid.into(),
        items: Vec::new(),
        awaiting_parent: false,
        deferred: false,
        created_at,
    }
}

pub(super) async fn spawn_consumer(
    pool: &Arc<HubPool>,
    engine: &Arc<NotifyEngine>,
) -> (
    mpsc::UnboundedReceiver<NotificationPayload>,
    tokio::task::JoinHandle<()>,
) {
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_notify_consumer(
        Arc::clone(pool),
        Arc::clone(engine),
        move |payload, _| {
            let _ = seen_tx.send(payload);
            std::future::ready(())
        },
        |_| std::future::ready(()),
    ));
    tokio::task::yield_now().await;
    (seen_rx, task)
}

pub(super) async fn recv_note(
    rx: &mut mpsc::UnboundedReceiver<NotificationPayload>,
    msg: &str,
) -> NotificationPayload {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect(msg)
        .expect("通知通道")
}

pub(super) async fn shutdown_consumer(
    pool: Arc<HubPool>,
    hubs: &[&str],
    task: tokio::task::JoinHandle<()>,
) {
    for hub in hubs {
        pool.remove_test_slot(hub);
    }
    drop(pool);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("消费者应退出")
        .expect("无 panic");
}

#[test]
fn reconcile_pending_preserves_catchup_until_and_apply_state_signals_reset() {
    let engine = NotifyEngine::new();
    let mut connected_hubs = HashSet::new();
    assert!(apply_connection_state(
        &mut connected_hubs,
        &engine,
        "h1",
        &connected(50),
    ));
    // 稳态心跳同序号不触发重置或中止。
    assert!(!apply_connection_state(
        &mut connected_hubs,
        &engine,
        "h1",
        &connected(50),
    ));
    // reconcile_pending 返回后必须保留 catchup_until=50，补齐期历史 TurnFinished 仍被抑制。
    assert!(engine.reconcile_pending("h1", &[], &[]).0.is_none());
    let suppressed = engine.process_envelope(
        "h1",
        &EventEnvelope {
            seq: 20,
            ts: 20_000,
            session_id: Some("s1".into()),
            event: finish("t-old", true, false, None),
        },
    );
    assert!(suppressed.is_empty(), "补齐期历史完工事件不得提前弹窗");

    // 追到目标序号 50 后，后续实时事件正常通知。
    let _ = engine.process_envelope(
        "h1",
        &EventEnvelope {
            seq: 50,
            ts: 50_000,
            session_id: Some("s1".into()),
            event: finish("t-edge", true, false, None),
        },
    );
    let live = engine.process_envelope(
        "h1",
        &EventEnvelope {
            seq: 51,
            ts: 51_000,
            session_id: Some("s1".into()),
            event: finish("t-live", true, false, None),
        },
    );
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].body, "已完成");

    // 清库重置（序号回退）必须返回 true 以中止旧对账任务。
    assert!(apply_connection_state(
        &mut connected_hubs,
        &engine,
        "h1",
        &connected(2),
    ));
}

#[tokio::test]
async fn lag_reset_aborts_stale_reconcile_and_drops_reply() {
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut rpc_rx = pool.insert_test_slot("h-r", connected(10));
    let engine = Arc::new(NotifyEngine::new());
    let (mut seen_rx, task) = spawn_consumer(&pool, &engine).await;
    pool.send_test_state("h-r", connected(10));
    pool.send_test_stream_lagged("h-r", 20);
    let mut first = tokio::time::timeout(Duration::from_secs(1), rpc_rx.recv())
        .await
        .expect("应发起旧对账")
        .expect("rpc");
    assert!(matches!(first.command, Command::ListPending));

    // 清库重置（Connected 回退到 seq=1）必须中止旧对账并作废其代号。
    pool.send_test_state("h-r", connected(1));
    tokio::time::timeout(Duration::from_secs(1), first.reply_tx.closed())
        .await
        .expect("清库重置应 abort 旧 ListPending 任务");

    // 即使随后到达 seq=2 实时事件也应正常发出，且不会收到旧对账通知。
    pool.send_test_envelope("h-r", 2, Some("s1"), finish("t-new", true, false, None));
    let got = recv_note(&mut seen_rx, "应收到重置后实时通知").await;
    assert_eq!(got.body, "已完成");
    assert!(seen_rx.try_recv().is_err());

    shutdown_consumer(pool, &["h-r"], task).await;
}

#[test]
fn deferred_question_suppresses_done_and_ring_protects_decision_slots() {
    use super::tests::{env, question, session};
    use super::{NotifyTarget, NotifyTargetKind, TAP_ACTION_ID};
    use mesh_protocol::{DecisionActor, Event, Reply};

    let engine = NotifyEngine::new();
    engine.observe_reply(
        "h1",
        &Reply::Session(Box::new(session("s1", "设计评审", None))),
    );
    let _ = engine.take_pending();

    // 1. 收到异步提问后发出「等待回答」通知，紧随其后的正常回合完成必须被抑制，绝不覆盖提问。
    let q_notes = engine.process_envelope(
        "h1",
        &env(1, Some("s1"), question("q-def", "s1", false, true)),
    );
    assert_eq!(q_notes.len(), 1);
    assert_eq!(q_notes[0].body, "等待回答");
    let q_target = q_notes[0].target.clone().expect("提问定位目标");
    let (q_id, _) = engine.register_sent_target(q_target.clone());

    let done_while_pending =
        engine.process_envelope("h1", &env(2, Some("s1"), finish("t1", true, false, None)));
    assert!(
        done_while_pending.is_empty(),
        "存在未决异步提问时必须抑制 Done 通知"
    );

    // 2. SentTargetRing 禁止用 Done / Failed 降级覆写同会话未决决策槽（Approval / Question）。
    let done_target = NotifyTarget::new("h1", Some("s1"), NotifyTargetKind::Done, Some("t1"), None)
        .expect("done");
    let failed_target =
        NotifyTarget::new("h1", Some("s1"), NotifyTargetKind::Failed, Some("t2"), None)
            .expect("failed");
    let (done_id, _) = engine.register_sent_target(done_target);
    assert_ne!(done_id, q_id, "Done 不得复用覆写未决 Question 槽位");
    let (failed_id, _) = engine.register_sent_target(failed_target);
    assert_eq!(failed_id, done_id, "信息类通知应复用同会话信息槽位");
    assert_ne!(failed_id, q_id, "Failed 不得复用覆写未决 Question 槽位");
    assert_eq!(
        engine.resolve_click(TAP_ACTION_ID, Some(q_id), |_| true),
        Some(q_target)
    );

    // 3. 提问已解决后，下一轮正常完工恢复发送「已完成」。
    let _ = engine.process_envelope(
        "h1",
        &env(
            3,
            Some("s1"),
            Event::QuestionResolved {
                question_id: "q-def".into(),
                answer: "方案 A".into(),
                resolved_by: DecisionActor::Human,
            },
        ),
    );
    let done_after =
        engine.process_envelope("h1", &env(4, Some("s1"), finish("t2", true, false, None)));
    assert_eq!(done_after.len(), 1);
    assert_eq!(done_after[0].body, "已完成");
}

#[tokio::test]
async fn stream_lagged_reconcile_marks_vanished_requests_resolved_and_dismisses() {
    use super::TAP_ACTION_ID;
    use super::tests::{approval, question};
    use mesh_protocol::Reply;

    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let mut rpc_rx = pool.insert_test_slot("h-sync", connected(1));
    let engine = Arc::new(NotifyEngine::new());
    let _ = engine.take_pending();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let (dismiss_tx, mut dismiss_rx) = mpsc::unbounded_channel::<Vec<i32>>();
    let engine_for_deliver = Arc::clone(&engine);
    let task = tokio::spawn(run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&engine),
        move |payload, _| {
            let id = payload
                .target
                .clone()
                .map(|target| engine_for_deliver.register_sent_target(target).0);
            let _ = seen_tx.send((payload, id));
            std::future::ready(())
        },
        move |ids| {
            let _ = dismiss_tx.send(ids);
            std::future::ready(())
        },
    ));
    tokio::task::yield_now().await;

    pool.send_test_state("h-sync", connected(1));
    pool.send_test_envelope(
        "h-sync",
        2,
        Some("s1"),
        approval("a-gone", "s1", "Bash", None),
    );
    let (_, gone_ap_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("a-gone")
        .expect("payload");
    let gone_ap_id = gone_ap_id.expect("a-gone 通知 ID");

    pool.send_test_envelope(
        "h-sync",
        3,
        Some("s2"),
        approval("a-keep", "s2", "Read", None),
    );
    let (_, keep_ap_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("a-keep")
        .expect("payload");
    let keep_ap_id = keep_ap_id.expect("a-keep 通知 ID");

    pool.send_test_envelope(
        "h-sync",
        4,
        Some("s3"),
        question("q-gone", "s3", false, true),
    );
    let (_, gone_q_id) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("q-gone")
        .expect("payload");
    let gone_q_id = gone_q_id.expect("q-gone 通知 ID");

    // 发生 StreamLagged 重同步：服务端 ListPending 仅剩 a-keep，a-gone 与 q-gone 均已处理消失。
    pool.send_test_stream_lagged("h-sync", 20);
    let rpc = tokio::time::timeout(Duration::from_secs(2), rpc_rx.recv())
        .await
        .expect("应发起 ListPending")
        .expect("rpc");
    assert!(matches!(rpc.command, Command::ListPending));
    let _ = rpc.reply_tx.send(Ok(Reply::Pending {
        approvals: vec![approval_req("a-keep", "s2", "Read", 3)],
        questions: Vec::new(),
    }));

    // 必须调用 dismiss 精确撤回已消失的 a-gone 与 q-gone，保留存活的 a-keep。
    let dismissed = tokio::time::timeout(Duration::from_secs(2), dismiss_rx.recv())
        .await
        .expect("应撤回过期通知")
        .expect("dismiss ids");
    assert!(dismissed.contains(&gone_ap_id));
    assert!(dismissed.contains(&gone_q_id));
    assert!(!dismissed.contains(&keep_ap_id));

    // 指尖竞态点击已消失的审批/提问时，因已被标记 resolved，必须退化去掉 request_id；存活项保持完整。
    let clicked_gone_ap = engine
        .resolve_click(TAP_ACTION_ID, Some(gone_ap_id), |_| true)
        .expect("应安全降级跳转会话");
    assert_eq!(clicked_gone_ap.session_id.as_deref(), Some("s1"));
    assert_eq!(clicked_gone_ap.request_id, None);
    let clicked_gone_q = engine
        .resolve_click(TAP_ACTION_ID, Some(gone_q_id), |_| true)
        .expect("应安全降级跳转会话");
    assert_eq!(clicked_gone_q.session_id.as_deref(), Some("s3"));
    assert_eq!(clicked_gone_q.request_id, None);
    let clicked_keep = engine
        .resolve_click(TAP_ACTION_ID, Some(keep_ap_id), |_| true)
        .expect("存活审批保持原定位");
    assert_eq!(clicked_keep.request_id.as_deref(), Some("a-keep"));

    // q-gone 已从对账快照消失，s3 后续完工不再被误抑制。
    pool.send_test_envelope("h-sync", 21, Some("s3"), finish("t-s3", true, false, None));
    let (done_note, _) = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("s3 应恢复完成通知")
        .expect("payload");
    assert_eq!(done_note.body, "已完成");

    shutdown_consumer(pool, &["h-sync"], task).await;
}
