//! Connector 通知漏弹全链路（BUG-759..765）与切链倒退回放（BUG-887）端到端回归测试。

use std::collections::VecDeque;
use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use mesh_connector::notify::{NotificationPayload, NotifyEngine, run_notify_consumer};
use mesh_connector::{ConnectionState, ConnectionVia, HubConfig, HubEvent, HubPool};
use mesh_protocol::{
    ApprovalRequest, ClientFrame, CollabChild, CollabTurn, CollabTurnStatus, Command, ErrorCode,
    ErrorPayload, Event, EventEnvelope, PROTOCOL_VERSION, ProviderKind, QuestionItem,
    QuestionRequest, QueuedMessage, Reply, RpcResult, ServerFrame, ServerInfo, Session,
    SessionStats, SessionStatus, TurnKind,
};
use mesh_transport::{Channel, Dialer, Endpoint, TransportError};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc};
use tokio::time::timeout;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const BOUND: Duration = Duration::from_secs(3);

struct MockChannel {
    inbound: AsyncMutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
}

struct MockPeer {
    inbound_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    outbound_rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

fn mock_pair() -> (MockChannel, MockPeer) {
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    (
        MockChannel {
            inbound: AsyncMutex::new(in_rx),
            outbound: out_tx,
        },
        MockPeer {
            inbound_tx: Some(in_tx),
            outbound_rx: out_rx,
        },
    )
}

impl MockPeer {
    fn send(&self, frame: &ServerFrame) -> TestResult {
        if let Some(tx) = &self.inbound_tx {
            let _ = tx.send(serde_json::to_vec(frame)?);
        }
        Ok(())
    }

    fn ev(&self, seq: u64, sid: Option<&str>, event: Event) -> TestResult {
        let envelope = EventEnvelope {
            seq,
            ts: seq as i64 * 1000,
            session_id: sid.map(str::to_owned),
            event,
        };
        self.send(&ServerFrame::Event { envelope })
    }

    async fn next_client(&mut self) -> TestResult<ClientFrame> {
        let raw = timeout(BOUND, self.outbound_rx.recv())
            .await?
            .ok_or("客户端通道关闭")?;
        Ok(serde_json::from_slice(&raw)?)
    }

    async fn finish_hello(&mut self, latest_seq: u64) -> TestResult<Option<u64>> {
        let ClientFrame::Hello { since_seq, .. } = self.next_client().await? else {
            return Err("首帧应为 Hello".into());
        };
        let server = ServerInfo {
            node_id: "hub-1".into(),
            name: "Hub".into(),
            version: "0.8.0".into(),
            platform: "macos".into(),
            data_dir: "/tmp".into(),
            log_path: "/tmp/server.log".into(),
        };
        self.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server,
            latest_seq,
            link: None,
            lan_addrs: Vec::new(),
        })?;
        Ok(since_seq)
    }

    /// 跳过并回复建连初始探活心跳，等待并回应 `Command::ListPending`。
    async fn reply_empty_pending(&mut self) -> TestResult {
        loop {
            match self.next_client().await? {
                ClientFrame::Heartbeat { ts } => self.send(&hb_ack(ts))?,
                ClientFrame::Request {
                    id,
                    command: Command::ListPending,
                } => {
                    let pending = Reply::Pending {
                        active_turns: None,
                        approvals: vec![],
                        questions: vec![],
                    };
                    return self.send(&ServerFrame::Response {
                        id,
                        result: RpcResult::Ok(Box::new(pending)),
                    });
                }
                other => return Err(format!("预期 ListPending，实际: {other:?}").into()),
            }
        }
    }

    fn close(&mut self) {
        self.inbound_tx = None;
    }
}

#[async_trait]
impl Channel for MockChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        self.outbound
            .send(payload)
            .map_err(|_| TransportError::Closed)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.inbound.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        "mock".into()
    }
}

#[derive(Default)]
struct ScriptedDialer {
    lan: Mutex<VecDeque<Result<MockChannel, &'static str>>>,
    relay: Mutex<VecDeque<Result<MockChannel, &'static str>>>,
}

impl ScriptedDialer {
    fn push(&self, relay: bool, out: Result<MockChannel, &'static str>) {
        let q = if relay { &self.relay } else { &self.lan };
        q.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(out);
    }
}

#[async_trait]
impl Dialer for ScriptedDialer {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        let q = match endpoint {
            Endpoint::LanWs { .. } => &self.lan,
            Endpoint::WssRelay { .. } => &self.relay,
        };
        match q.lock().unwrap_or_else(PoisonError::into_inner).pop_front() {
            Some(Ok(ch)) => Ok(Box::new(ch)),
            Some(Err(msg)) => Err(TransportError::Connect(msg.into())),
            None => Err(TransportError::Connect("no channel".into())),
        }
    }
}

fn hb_ack(ts: i64) -> ServerFrame {
    ServerFrame::HeartbeatAck {
        ts,
        lan_addrs: Vec::new(),
    }
}

fn finish_ev(turn_id: &str, ok: bool) -> Event {
    Event::TurnFinished {
        turn_id: turn_id.into(),
        ok,
        interrupted: false,
        error: (!ok).then(|| ErrorPayload::new(ErrorCode::TurnFailed, "failed")),
        duration_ms: 5,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    }
}

fn sess(
    id: &str,
    title: &str,
    pid: Option<&str>,
    st: SessionStatus,
    ts: i64,
) -> TestResult<Session> {
    let v = serde_json::json!({"id": id, "title": title, "provider": "codex", "model": "gpt-5.4",
        "permission": "auto", "status": st, "parent_id": pid, "archived": false, "unread": false,
        "context_used": null, "context_limit": 0, "created_at": 0, "updated_at": ts});
    Ok(serde_json::from_value(v)?)
}

fn qmsg(id: &str) -> QueuedMessage {
    QueuedMessage {
        id: id.into(),
        text: "next".into(),
        images: vec![],
        send_key: None,
    }
}

fn cturn(tid: &str, pid: &str, cid: &str, status: CollabTurnStatus) -> TestResult<CollabTurn> {
    let v = serde_json::json!({"turn_id": tid, "parent_id": pid, "child_id": cid, "round": 1, "status": status, "created_at": 100});
    Ok(serde_json::from_value(v)?)
}

fn cchild(cid: &str, status: SessionStatus, turns: Vec<CollabTurn>) -> CollabChild {
    CollabChild {
        child_id: cid.into(),
        title: "后台子".into(),
        provider: ProviderKind::Codex,
        model: "gpt-5.4".into(),
        status,
        archived: false,
        active_bg_tasks: 0,
        turns,
    }
}

fn detail(
    s: Session,
    queue: Vec<QueuedMessage>,
    queue_held: bool,
    as_of_seq: u64,
    collab: Vec<CollabChild>,
) -> Reply {
    Reply::SessionDetail {
        session: Box::new(s),
        events: vec![],
        has_more: false,
        queue,
        queue_held,
        pending_approvals: vec![],
        pending_questions: vec![],
        stats: Some(SessionStats {
            as_of_seq,
            ..Default::default()
        }),
        collab,
    }
}

struct LiveHarness {
    pool: Arc<HubPool>,
    engine: Arc<NotifyEngine>,
    raw: broadcast::Receiver<HubEvent>,
    notes_rx: mpsc::UnboundedReceiver<NotificationPayload>,
    dismiss_rx: mpsc::UnboundedReceiver<Vec<i32>>,
    consumer: tokio::task::JoinHandle<()>,
}

impl LiveHarness {
    async fn start(dialer: Arc<ScriptedDialer>, with_relay: bool) -> TestResult<Self> {
        let pool = Arc::new(HubPool::new(dialer));
        let engine = Arc::new(NotifyEngine::new());
        let raw = pool.subscribe();
        let (notes_tx, notes_rx) = mpsc::unbounded_channel();
        let (dismiss_tx, dismiss_rx) = mpsc::unbounded_channel();
        let eng = Arc::clone(&engine);
        let consumer = tokio::spawn(run_notify_consumer(
            Arc::clone(&pool),
            Arc::clone(&engine),
            move |payload, _| {
                if let Some(t) = payload.target.clone() {
                    let _ = eng.register_sent_target(t);
                }
                let _ = notes_tx.send(payload);
                std::future::ready(())
            },
            move |ids| {
                let _ = dismiss_tx.send(ids);
                std::future::ready(())
            },
        ));
        tokio::task::yield_now().await;
        pool.connect(HubConfig {
            hub_id: "hub-1".into(),
            name: "Hub".into(),
            lan_urls: vec!["ws://127.0.0.1:9001".into()],
            relay_url: with_relay.then(|| "wss://relay.example.test/ws".into()),
            hub_pub_key: None,
            token: Some("tok".into()),
            network_mode: Default::default(),
        })
        .await?;
        Ok(Self {
            pool,
            engine,
            raw,
            notes_rx,
            dismiss_rx,
            consumer,
        })
    }

    async fn next_note(&mut self) -> TestResult<NotificationPayload> {
        timeout(BOUND, self.notes_rx.recv())
            .await?
            .ok_or_else(|| "通知通道关闭".into())
    }

    async fn expect_done(&mut self, peer: &MockPeer, seq: u64, sid: &str, tid: &str) -> TestResult {
        peer.ev(seq, Some(sid), finish_ev(tid, true))?;
        assert_eq!(self.next_note().await?.body, "已完成");
        Ok(())
    }

    async fn wait_event(&mut self, mut pred: impl FnMut(&HubEvent) -> bool) -> TestResult {
        timeout(BOUND, async {
            loop {
                if let Ok(ev) = self.raw.recv().await
                    && pred(&ev)
                {
                    return;
                }
            }
        })
        .await?;
        Ok(())
    }

    async fn wait_via(&mut self, via: ConnectionVia) -> TestResult {
        self.wait_event(|ev| {
            matches!(
                ev,
                HubEvent::StateChanged { state: ConnectionState::Connected { via: g, .. }, .. }
                    if *g == via
            )
        })
        .await
    }

    async fn wait_seq(&mut self, target: u64) -> TestResult {
        self.wait_event(
            |ev| matches!(ev, HubEvent::Envelope { envelope, .. } if envelope.seq == target),
        )
        .await
    }

    async fn shutdown(self) {
        let _ = self.pool.disconnect("hub-1").await;
        drop(self.pool);
        let _ = timeout(BOUND, self.consumer).await;
    }
}

async fn start_lan_pair() -> TestResult<(LiveHarness, MockPeer, MockPeer)> {
    let dialer = Arc::new(ScriptedDialer::default());
    let (c1, mut p1) = mock_pair();
    let (c2, p2) = mock_pair();
    dialer.push(false, Ok(c1));
    dialer.push(false, Ok(c2));
    let mut h = LiveHarness::start(dialer, false).await?;
    assert_eq!(p1.finish_hello(10).await?, None);
    h.wait_via(ConnectionVia::Lan).await?;
    Ok((h, p1, p2))
}

#[tokio::test]
async fn bug_887_and_765_switchback_resync_monotonic_and_hot_cutover_notifies() -> TestResult {
    let dialer = Arc::new(ScriptedDialer::default());
    let ((relay_ch, mut relay_peer), (lan_ch, mut lan_peer)) = (mock_pair(), mock_pair());
    dialer.push(false, Err("down"));
    dialer.push(true, Ok(relay_ch));
    dialer.push(false, Ok(lan_ch));

    let mut h = LiveHarness::start(dialer, true).await?;
    assert_eq!(relay_peer.finish_hello(10).await?, None);
    h.wait_via(ConnectionVia::Relay).await?;

    h.expect_done(&relay_peer, 11, "s1", "t11").await?;
    for seq in 12..=15 {
        relay_peer.ev(seq, Some("s1"), Event::TextDelta { text: "x".into() })?;
    }
    h.wait_seq(15).await?;

    h.pool.wake_active();
    let ClientFrame::Heartbeat { ts } = relay_peer.next_client().await? else {
        return Err("预期 Relay 唤醒探活心跳".into());
    };
    relay_peer.send(&hb_ack(ts))?;
    let _ = lan_peer.finish_hello(17).await?;
    h.wait_via(ConnectionVia::Lan).await?;

    lan_peer.send(&ServerFrame::StreamResync { latest_seq: 12 })?;
    for dup in 13..=15 {
        lan_peer.ev(dup, Some("s1"), finish_ev("dup-replay", true))?;
    }
    lan_peer.ev(16, Some("s1"), finish_ev("t16", true))?;
    lan_peer.ev(17, Some("s1"), finish_ev("t17", false))?;

    assert_eq!(h.next_note().await?.body, "已完成");
    assert_eq!(h.next_note().await?.body, "出错：本轮执行失败");
    assert!(h.notes_rx.try_recv().is_err());
    while let Ok(ev) = h.raw.try_recv() {
        assert!(!matches!(ev, HubEvent::StreamLagged { latest_seq, .. } if latest_seq < 15));
        if let HubEvent::Envelope { envelope, .. } = ev {
            assert!(envelope.seq > 15);
        }
    }
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn bug_759_760_761_762_followup_held_resync_and_observe_reply_self_heal() -> TestResult {
    let (mut h, mut peer, _unused) = start_lan_pair().await?;
    let (run, idle) = (SessionStatus::Running, SessionStatus::Idle);
    let upd = |id, t, p, st, ts| -> TestResult<Event> {
        Ok(Event::SessionUpdated {
            session: Box::new(sess(id, t, p, st, ts)?),
        })
    };
    let chat = |id: &str| Event::TurnStarted {
        turn_id: id.into(),
        kind: TurnKind::Chat,
    };
    let init = vec![
        sess("p1", "主会话", None, idle, 100)?,
        sess("c1", "后台子", Some("p1"), idle, 100)?,
        sess("p2", "手动父", None, idle, 100)?,
        sess("c2", "手动子", Some("p2"), idle, 100)?,
    ];
    h.engine
        .observe_reply("hub-1", &Reply::Sessions { sessions: init });

    // BUG-759A：父派工首轮静默，随后子长期驻留期间用户直聊 p1 照常通知。
    peer.ev(11, Some("p1"), chat("pt-del"))?;
    peer.ev(12, Some("c1"), upd("c1", "后台子", Some("p1"), run, 200)?)?;
    let ct_run = cturn("ct-1", "p1", "c1", CollabTurnStatus::Running)?;
    peer.ev(13, Some("p1"), Event::CollabTurnUpdated { turn: ct_run })?;
    peer.ev(14, Some("p1"), finish_ev("pt-del", true))?;
    peer.ev(15, Some("p1"), chat("pt-chat"))?;
    peer.ev(16, Some("p1"), finish_ev("pt-chat", true))?;
    let note = h.next_note().await?;
    assert_eq!(note.title, "主会话");
    assert_eq!(
        note.target.as_ref().and_then(|t| t.turn_id.as_deref()),
        Some("pt-chat")
    );

    // BUG-759B：手动子会话（有 TurnStarted 无 CollabTurnUpdated）不静音父会话。
    peer.ev(17, Some("c2"), upd("c2", "手动子", Some("p2"), run, 200)?)?;
    peer.ev(18, Some("c2"), chat("manual-c"))?;
    peer.ev(19, Some("p2"), finish_ev("p2-done", true))?;
    assert_eq!(h.next_note().await?.title, "手动父");

    // BUG-759C & BUG-760：搁置态队列（事件与 SessionDetail）不静音 Done。
    let q_ev = |id, held| Event::QueueUpdated {
        queue: vec![qmsg(id)],
        held,
    };
    peer.ev(20, Some("p1"), q_ev("q1", true))?;
    h.expect_done(&peer, 21, "p1", "pt-held").await?;
    let p2_d = detail(
        sess("p2", "手动父", None, idle, 300)?,
        vec![qmsg("q2")],
        true,
        21,
        vec![],
    );
    h.engine.observe_reply("hub-1", &p2_d);
    h.expect_done(&peer, 22, "p2", "p2-held").await?;

    // BUG-762：同 seq 清队列 + record_collab_child 刷回 Idle；同 ms Sessions；CollabSnapshot。
    peer.ev(23, Some("p1"), q_ev("q3", false))?;
    h.expect_done(&peer, 24, "fence", "f-24").await?;
    let d1 = detail(
        sess("p1", "主会话", None, idle, 300)?,
        vec![],
        false,
        23,
        vec![cchild("c1", idle, vec![])],
    );
    h.engine.observe_reply("hub-1", &d1);
    h.expect_done(&peer, 25, "p1", "pt-heal-1").await?;

    peer.ev(26, Some("c1"), upd("c1", "后台子", Some("p1"), run, 500)?)?;
    h.expect_done(&peer, 27, "fence", "f-27").await?;
    let same_ms = Reply::Sessions {
        sessions: vec![sess("c1", "后台子", Some("p1"), idle, 500)?],
    };
    h.engine.observe_reply("hub-1", &same_ms);
    h.expect_done(&peer, 28, "p1", "pt-heal-2").await?;

    peer.ev(29, Some("c1"), upd("c1", "后台子", Some("p1"), run, 600)?)?;
    h.expect_done(&peer, 30, "fence", "f-30").await?;
    let done_c = cchild(
        "c1",
        idle,
        vec![cturn("ct-1", "p1", "c1", CollabTurnStatus::Done)?],
    );
    h.engine.observe_reply(
        "hub-1",
        &Reply::CollabSnapshot {
            collab: vec![done_c],
        },
    );
    h.expect_done(&peer, 31, "p1", "pt-heal-3").await?;

    // BUG-761：StreamResync 清理脏 has_queued=true 与子会话 Running 并触发 ListPending。
    peer.ev(32, Some("p1"), q_ev("q4", false))?;
    peer.ev(33, Some("c1"), upd("c1", "后台子", Some("p1"), run, 700)?)?;
    peer.send(&ServerFrame::StreamResync { latest_seq: 40 })?;
    peer.reply_empty_pending().await?;
    peer.ev(41, Some("p1"), finish_ev("pt-resync", true))?;
    let resync_note = h.next_note().await?;
    assert_eq!(
        (resync_note.title.as_str(), resync_note.body.as_str()),
        ("主会话", "已完成")
    );
    h.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn bug_763_catchup_quiet_timeout_releases_pending_when_filtered_tail_skipped() -> TestResult {
    let (mut h, mut peer1, mut peer2) = start_lan_pair().await?;
    peer1.close();
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(peer2.finish_hello(20).await?, Some(10));
    h.wait_via(ConnectionVia::Lan).await?;

    let req = ApprovalRequest {
        id: "ap-tail-skip".into(),
        session_id: "s2".into(),
        tool_name: "Bash".into(),
        summary: "cmd".into(),
        detail: None,
        created_at: 1,
    };
    peer2.ev(11, Some("s2"), Event::ApprovalRequested { request: req })?;
    h.wait_seq(11).await?;
    assert!(h.notes_rx.try_recv().is_err());

    tokio::time::advance(Duration::from_millis(2100)).await;
    let summary = h.next_note().await?;
    assert_eq!(summary.body, "有 1 条待处理的审批或提问");
    assert_eq!(
        summary
            .target
            .as_ref()
            .and_then(|t| t.request_id.as_deref()),
        Some("ap-tail-skip")
    );
    h.expect_done(&peer2, 21, "s2", "t-after-quiet").await?;
    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn bug_764_reconnect_reconciles_vanished_deferred_questions_after_hub_restart() -> TestResult
{
    let (mut h, mut peer1, mut peer2) = start_lan_pair().await?;
    let q_req = QuestionRequest {
        id: "q-def".into(),
        session_id: "s1".into(),
        items: vec![QuestionItem {
            id: "i1".into(),
            prompt: "confirm?".into(),
            options: vec![],
            multi_select: false,
            required: false,
            allow_text: true,
        }],
        deferred: true,
        awaiting_parent: false,
        created_at: 1,
    };
    peer1.ev(11, Some("s1"), Event::QuestionRequested { request: q_req })?;
    assert_eq!(h.next_note().await?.body, "等待回答");

    peer1.close();
    assert_eq!(peer2.finish_hello(11).await?, Some(11));
    peer2.reply_empty_pending().await?;
    let dismissed = timeout(BOUND, h.dismiss_rx.recv())
        .await?
        .ok_or("dismiss 关闭")?;
    assert!(!dismissed.is_empty());
    h.expect_done(&peer2, 12, "s1", "t-after-restart").await?;
    h.shutdown().await;
    Ok(())
}
