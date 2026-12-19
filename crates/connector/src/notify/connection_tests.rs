use std::collections::HashSet;

use mesh_protocol::{CollabChild, ProviderKind, QueuedMessage, Reply, ServerInfo, SessionStatus};

use crate::traits::{ConnectionState, ConnectionVia};

use super::tests::{finish, note, send, session};
use super::{
    NotifyEngine, apply_connection_state, reconcile_connection_states, run_notify_consumer,
};

fn connected(latest_seq: u64) -> ConnectionState {
    ConnectionState::Connected {
        server: ServerInfo {
            node_id: "h1".into(),
            name: "Mac".into(),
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

#[test]
fn connecting_transition_rearms_catchup_and_handles_hub_reset_without_breaking_heartbeat() {
    let engine = NotifyEngine::new();
    let mut connected_hubs = HashSet::new();

    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(10));
    assert_eq!(
        send(
            &engine,
            "h1",
            11,
            Some("s1"),
            finish("t1", true, false, None)
        )
        .len(),
        1
    );

    // 稳态心跳刷新携带当前已追平的 latest_seq，不得误开启补齐窗口。
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(11));
    assert_eq!(
        send(
            &engine,
            "h1",
            12,
            Some("s1"),
            finish("t2", true, false, None)
        )
        .len(),
        1
    );

    // 无感切链（不经 Connecting/Reconnecting）若休眠唤醒跳号，必须建立补齐抑制窗口避免历史风暴。
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(30));
    assert!(
        send(
            &engine,
            "h1",
            15,
            Some("s1"),
            finish("t-cutover-old", true, false, None)
        )
        .is_empty()
    );
    assert_eq!(
        send(
            &engine,
            "h1",
            31,
            Some("s1"),
            finish("t-cutover-live", true, false, None)
        )
        .len(),
        1
    );

    // 无感切链若遇 Hub 清库重建导致序号回退，必须立即复位游标，不能永久静音。
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(3));
    assert_eq!(
        send(
            &engine,
            "h1",
            4,
            Some("s1"),
            finish("t-cutover-reset", true, false, None)
        )
        .len(),
        1
    );

    // 修改网络配置重建连接时，经 Connecting -> Connected 必须重装补齐窗口。
    apply_connection_state(
        &mut connected_hubs,
        &engine,
        "h1",
        &ConnectionState::Connecting,
    );
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(20));
    assert!(
        send(
            &engine,
            "h1",
            15,
            Some("s1"),
            finish("t-old", true, false, None)
        )
        .is_empty()
    );
    assert_eq!(
        send(
            &engine,
            "h1",
            21,
            Some("s1"),
            finish("t-live", true, false, None)
        )
        .len(),
        1
    );

    // Hub 重建后序号倒退，经 Connecting -> Connected 必须复位游标，不能永久静音。
    apply_connection_state(
        &mut connected_hubs,
        &engine,
        "h1",
        &ConnectionState::Connecting,
    );
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(3));
    assert_eq!(
        send(
            &engine,
            "h1",
            4,
            Some("s1"),
            finish("t-reset", true, false, None)
        )
        .len(),
        1
    );
}

#[test]
fn session_detail_populates_queue_and_active_collab_children() {
    let n = NotifyEngine::new();
    let parent = session("p1", "主会话", None);
    let detail = |queue, child_status| Reply::SessionDetail {
        session: Box::new(parent.clone()),
        events: Vec::new(),
        has_more: false,
        queue,
        pending_approvals: Vec::new(),
        pending_questions: Vec::new(),
        stats: None,
        collab: vec![CollabChild {
            child_id: "c1".into(),
            title: "子调研".into(),
            provider: ProviderKind::Codex,
            model: "gpt-5.4".into(),
            status: child_status,
            archived: false,
            turns: Vec::new(),
        }],
    };
    n.observe_reply(
        "h1",
        &detail(
            vec![QueuedMessage {
                id: "q1".into(),
                text: "继续".into(),
                images: Vec::new(),
                queued_at: 1,
            }],
            SessionStatus::Running,
        ),
    );
    assert!(send(&n, "h1", 1, Some("p1"), finish("t1", true, false, None)).is_empty());
    assert!(send(&n, "h1", 2, Some("c1"), finish("ct1", true, false, None)).is_empty());

    n.observe_reply("h1", &detail(Vec::new(), SessionStatus::Idle));
    assert_eq!(
        send(&n, "h1", 3, Some("p1"), finish("t2", true, false, None)),
        vec![note("主会话", "已完成")]
    );
}

#[tokio::test]
async fn lagged_consumer_reconciles_db_reset_and_disconnected_hubs() {
    use std::sync::Arc;
    use tokio::sync::mpsc;

    use crate::conn::ConnectionProfile;
    use crate::pool::HubPool;

    let engine = Arc::new(NotifyEngine::new());
    let mut connected_hubs = HashSet::new();

    // 1. 单元测试 reconcile_connection_states：清库重连（序号倒退）与断线移除均正确对账。
    apply_connection_state(&mut connected_hubs, &engine, "h1", &connected(500));
    apply_connection_state(&mut connected_hubs, &engine, "h2", &connected(20));
    assert_eq!(
        send(
            &engine,
            "h1",
            501,
            Some("s1"),
            finish("t-before", true, false, None)
        )
        .len(),
        1
    );
    // h1 经历清库重连后序号回退至 3，h2 已不在快照中。
    reconcile_connection_states(&mut connected_hubs, &engine, &[("h1".into(), connected(3))]);
    assert!(connected_hubs.contains("h1"));
    assert!(!connected_hubs.contains("h2"));
    assert_eq!(
        send(
            &engine,
            "h1",
            4,
            Some("s1"),
            finish("t-after-reset", true, false, None)
        )
        .len(),
        1,
        "Lagged 对账后清库重连的后续事件不得被旧游标永久静音"
    );

    // 2. 端到端验证 run_notify_consumer 触发真实广播 Lagged 后先重建订阅再对账，旧尾部过期 StateChanged 不会覆写。
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    pool.set_test_slot_state("h-reset", connected(100));
    pool.set_test_slot_state("h-sync", connected(10));
    let live_engine = Arc::new(NotifyEngine::new());
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_notify_consumer(
        Arc::clone(&pool),
        Arc::clone(&live_engine),
        move |payload, _| {
            let _ = seen_tx.send(payload);
            std::future::ready(())
        },
    ));
    tokio::task::yield_now().await;
    // 先让 consumer 真实记录 h-reset 已在线且 last_seen_seq 推进到 101，同时在 h-sync 挂一条补齐审批作确定性同步栅栏。
    pool.send_test_state("h-reset", connected(100));
    pool.send_test_state("h-sync", connected(10));
    pool.send_test_envelope(
        "h-sync",
        5,
        Some("s-sync"),
        super::tests::approval("a-sync", "s-sync", "Read", None),
    );
    pool.send_test_envelope("h-reset", 101, Some("s1"), finish("old", true, false, None));
    let before = tokio::time::timeout(std::time::Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("等待初始通知超时")
        .expect("通知通道");
    assert_eq!(before.body, "已完成");

    // 模拟清库重连（latest_seq 回退至 2）被 Lagged 跳过，且旧广播尾部夹带一条过期 Connected(100) 状态帧。
    pool.set_test_slot_state("h-reset", connected(2));
    pool.broadcast_test_lag("h-reset");
    pool.send_test_state("h-reset", connected(100));
    // 等待 Lagged 触发重订 + 对账 + 补齐汇总投递，证明订阅边界与对账已完成。
    let lag_summary = tokio::time::timeout(std::time::Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("等待 Lagged 汇总通知超时")
        .expect("通知通道");
    assert!(lag_summary.body.contains("待处理的审批或提问"));

    // 随后到来的 seq=3 新完工事件必须正常通知（未被旧尾部 Connected(100) 覆写）。
    pool.send_test_envelope(
        "h-reset",
        3,
        Some("s1"),
        finish("after-lag", true, false, None),
    );
    let got = tokio::time::timeout(std::time::Duration::from_secs(2), seen_rx.recv())
        .await
        .expect("等待 Lagged 后通知超时")
        .expect("通知通道");
    assert_eq!(got.body, "已完成");
    pool.remove_test_slot("h-reset");
    pool.remove_test_slot("h-sync");
    drop(pool);
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("释放连接池后通知循环应退出")
        .expect("通知循环异常");
}

#[test]
fn archived_catchup_and_live_facts_win_over_late_rpc() {
    use super::tests::{approval, question};
    use mesh_protocol::{Event, SessionStats};
    let n = NotifyEngine::new();
    n.on_connected("h", 4);
    send(&n, "h", 1, Some("s"), approval("a", "s", "Read", None));
    send(&n, "h", 2, Some("s"), question("q", "s", false, true));
    let mut archived = session("s", "已归档", None);
    archived.archived = true;
    send(
        &n,
        "h",
        3,
        None,
        Event::SessionUpdated {
            session: Box::new(archived),
        },
    );
    assert!(send(&n, "h", 4, None, Event::BgTasksChanged).is_empty());

    let mut child = session("c", "当前子会话", Some("p"));
    child.updated_at = 100;
    send(
        &n,
        "h",
        5,
        Some("c"),
        Event::SessionUpdated {
            session: Box::new(child),
        },
    );
    send(
        &n,
        "h",
        6,
        Some("p"),
        Event::QueueUpdated { queue: Vec::new() },
    );
    let late = Reply::SessionDetail {
        session: Box::new(session("p", "父会话", None)),
        events: vec![],
        has_more: false,
        queue: vec![QueuedMessage {
            id: "q".into(),
            text: "旧排队".into(),
            images: vec![],
            queued_at: 0,
        }],
        pending_approvals: vec![],
        pending_questions: vec![],
        stats: Some(SessionStats {
            as_of_seq: 2,
            ..Default::default()
        }),
        collab: vec![CollabChild {
            child_id: "c".into(),
            title: "旧子会话".into(),
            provider: ProviderKind::Codex,
            model: "m".into(),
            status: SessionStatus::Running,
            archived: false,
            turns: vec![],
        }],
    };
    n.observe_reply("h", &late);
    n.observe_reply("h", &Reply::Session(Box::new(session("c", "旧名称", None))));
    assert_eq!(
        send(&n, "h", 7, Some("p"), finish("t1", true, false, None)),
        vec![note("父会话", "已完成")]
    );
    assert!(send(&n, "h", 8, Some("c"), finish("t2", true, false, None)).is_empty());
}

#[test]
fn catchup_bounds_deferred_and_pending_and_never_displays_diagnostics() {
    use super::tests::question;
    use mesh_protocol::{ErrorCode, ErrorPayload, Event};
    let n = NotifyEngine::new();
    n.on_connected("h", 514);
    for i in 1..=513 {
        let id = format!("q{i}");
        assert!(send(&n, "h", i, Some("s"), question(&id, "s", false, true)).is_empty());
    }
    assert_eq!(
        send(&n, "h", 514, None, Event::BgTasksChanged),
        vec![note("MeshAgent", "有 512 条待处理的审批或提问")]
    );
    let mut failed = finish("t", false, false, None);
    if let Event::TurnFinished { error, .. } = &mut failed {
        *error = Some(ErrorPayload::new(
            ErrorCode::AgentExited,
            "私有目录与调试信息",
        ));
    }
    assert_eq!(
        send(&n, "h", 515, Some("s"), failed),
        vec![note("MeshAgent", "出错：Agent 进程意外退出")]
    );
}
