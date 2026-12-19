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
        server: ServerInfo {
            node_id: "h1".into(),
            name: "Hub".into(),
            version: "0.6.5".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/server.log".into(),
        },
        link: None,
        latest_seq,
        latency_ms: Some(1),
        via: ConnectionVia::Lan,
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
    assert!(engine.reconcile_pending("h1", &[], &[]).is_none());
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
