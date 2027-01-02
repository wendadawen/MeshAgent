//! 网关连接握手、异常帧与并发撤权单元测试。

use super::handle_connection;
use crate::gateway::stream_sync::request_id;
use crate::gateway::tests::{
    SendGate, TestChannel, connect, encode_hello, new_test_child, new_test_session, next_frame,
    pair_link, pub_hub, send_hb, test_app_state, within,
};
use mesh_protocol::{ErrorCode, Event, HubScope, ServerFrame};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[test]
fn extracts_id_only_from_request_frames() {
    let unknown = br#"{"frame":"request","id":7,"command":{"type":"future_command"}}"#;
    assert_eq!(request_id(unknown), Some(7));
    assert_eq!(request_id(br#"{"frame":"heartbeat","ts":1}"#), None);
    assert_eq!(request_id(b"not json"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_revoked_between_authenticate_and_welcome_is_rejected_without_welcome() {
    let (_dir, state) = test_app_state().await.unwrap();
    let (admin, _) = pair_link(&state, "主端").await;
    let (victim, token) = pair_link(&state, "待撤销端").await;
    let ev = Event::HubInvalidated {
        scope: HubScope::Links,
    };
    state.store.append_event(None, ev).await.unwrap();
    let (auth, aid, vid) = (Arc::clone(&state.auth), admin.id, victim.id);
    let rt = tokio::runtime::Handle::current();
    let hook = Box::new(move || {
        let _ = std::thread::spawn(move || {
            let _ = rt.block_on(auth.revoke_link(&aid, &vid));
        })
        .join();
    });
    let (ch, in_tx, mut out_rx) = TestChannel::pair(None, Some(hook));
    let _ = in_tx.send(encode_hello(Some(token), None));
    drop(in_tx);
    handle_connection(ch, Arc::clone(&state)).await;
    let first = next_frame(&mut out_rx).await;
    assert!(
        matches!(first, ServerFrame::Rejected { error } if error.code == ErrorCode::Unauthorized)
    );
    assert!(out_rx.try_recv().is_err());
}

#[tokio::test]
async fn consecutive_ephemeral_events_do_not_need_a_persistent_wakeup()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (_, token) = pair_link(&state, "控制端").await;
    let (ch, incoming, mut out) = TestChannel::pair(None, None);
    let task = tokio::spawn(handle_connection(ch, Arc::clone(&state)));
    incoming.send(encode_hello(Some(token), None))?;
    assert!(matches!(
        next_frame(&mut out).await,
        ServerFrame::Welcome { .. }
    ));
    for ts in 1..=3 {
        let event = mesh_protocol::EventEnvelope {
            seq: 0,
            ts,
            session_id: None,
            event: Event::BgTasksChanged,
        };
        state.ephemeral_tx.send(event.clone())?;
        assert_eq!(
            next_frame(&mut out).await,
            ServerFrame::Event { envelope: event }
        );
    }
    drop(incoming);
    tokio::time::timeout(std::time::Duration::from_secs(3), task).await??;
    Ok(())
}

#[tokio::test]
async fn inflight_limit_rejects_with_rate_limited_instead_of_session_busy()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{Connection, handle_client};
    use crate::gateway::stream_sync::OutboundWriter;
    use mesh_protocol::{ClientFrame, Command, RpcResult};
    use tokio::sync::{Semaphore, watch};

    let (_dir, state) = test_app_state().await?;
    let (ch, _incoming, mut out) = TestChannel::pair(None, None);
    let channel: Arc<dyn mesh_transport::Channel> = Arc::from(ch);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    let conn_id = uuid::Uuid::new_v4();
    let conn = Connection {
        conn_id,
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: None,
        cancel_rx,
        inflight: Arc::new(Semaphore::new(0)),
    };

    assert!(
        handle_client(
            &conn,
            ClientFrame::Request {
                id: 99,
                command: Command::ListPending,
            },
        )
        .await
    );
    let frame = next_frame(&mut out).await;
    assert!(matches!(
        frame,
        ServerFrame::Response {
            id: 99,
            result: RpcResult::Err(err)
        } if err.code == ErrorCode::RateLimited
    ));

    // 限流触发时 SetFocus 也必须返回 RateLimited 且绝不预污染 FocusRegistry。
    assert!(
        handle_client(
            &conn,
            ClientFrame::Request {
                id: 100,
                command: Command::SetFocus {
                    session_id: Some("s1".into()),
                    active: true,
                    desktop: true,
                    stream: mesh_protocol::StreamFilter::None,
                },
            },
        )
        .await
    );
    let focus_frame = next_frame(&mut out).await;
    assert!(matches!(
        focus_frame,
        ServerFrame::Response {
            id: 100,
            result: RpcResult::Err(err)
        } if err.code == ErrorCode::RateLimited
    ));
    assert!(!state.focus.should_skip_body_stream(conn_id, Some("s1")));
    assert!(
        !state
            .focus
            .has_other_desktop_viewing(uuid::Uuid::new_v4(), Some("s1"))
    );
    let _ = cancel_tx.send(true);
    writer.abort();
    drop(conn);
    drop(writer);
    let _ = writer_task.await;
    Ok(())
}

#[tokio::test]
async fn control_preempts_data_and_revocation_never_poisons_inflight_send() {
    let (_dir, state) = test_app_state().await.unwrap();
    let (admin, _) = pair_link(&state, "主端").await;
    let (victim, token) = pair_link(&state, "受测端").await;
    let gate = Arc::<SendGate>::default();
    let (conn, in_tx, mut out, _) = connect(&state, Some(Arc::clone(&gate)), token, None).await;

    gate.arm_next_event.store(true, Ordering::SeqCst);
    pub_hub(&state, HubScope::Links).await;
    within(gate.entered.notified()).await;
    pub_hub(&state, HubScope::Mcps).await;
    pub_hub(&state, HubScope::Settings).await;
    send_hb(&in_tx, 77).await;
    gate.release.notify_one();
    let mut kinds = Vec::new();
    for _ in 0..4 {
        kinds.push(match next_frame(&mut out).await {
            ServerFrame::Event { .. } => "ev",
            ServerFrame::HeartbeatAck { ts: 77, .. } => "hb",
            other => panic!("意外帧: {other:?}"),
        });
    }
    assert_eq!(kinds, ["ev", "hb", "ev", "ev"]);

    gate.arm_next_event.store(true, Ordering::SeqCst);
    pub_hub(&state, HubScope::Links).await;
    within(gate.entered.notified()).await;
    pub_hub(&state, HubScope::Providers).await;
    assert!(state.auth.revoke_link(&admin.id, &victim.id).await.unwrap());
    in_tx.wait_revocation_queued(&state.auth).await;
    assert!(!gate.poisoned.load(Ordering::SeqCst));
    gate.release.notify_one();
    assert!(matches!(
        next_frame(&mut out).await,
        ServerFrame::Event { .. }
    ));
    assert!(
        matches!(next_frame(&mut out).await, ServerFrame::Rejected { error } if error.code == ErrorCode::Unauthorized)
    );
    within(conn).await.unwrap();
    assert!(out.try_recv().is_err());
}

#[tokio::test]
async fn welcome_global_latest_seq_and_small_batch_catchup_with_heartbeat() {
    let (_dir, state) = test_app_state().await.unwrap();
    let (_, token) = pair_link(&state, "客户端").await;
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let (store, mut visible_seq, mut raw_seq) = (state.store.as_ref(), 0, 0);
    for i in 0..20 {
        let ev = Event::TextDelta {
            text: format!("v{i}"),
        };
        visible_seq = store.append_event(Some(&parent.id), ev).await.unwrap().seq;
    }
    for i in 0..3 {
        let ev = Event::TextDelta {
            text: format!("c{i}"),
        };
        raw_seq = store.append_event(Some(&child.id), ev).await.unwrap().seq;
    }
    let recent = store.list_recent_events(None, 3).await.unwrap();
    let seqs: Vec<u64> = recent.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![raw_seq, raw_seq - 1, raw_seq - 2]);
    let prev = store.list_recent_events(Some(seqs[2]), 2).await.unwrap();
    assert!(prev.len() == 2 && prev[0].seq > prev[1].seq && prev[0].seq < seqs[2]);

    let (c1, in1, mut out1, w1) = connect(&state, None, token.clone(), Some(visible_seq)).await;
    assert_eq!(w1, raw_seq);
    assert_eq!(
        next_frame(&mut out1).await,
        ServerFrame::StreamResync {
            latest_seq: raw_seq
        }
    );
    send_hb(&in1, 11).await;
    assert!(matches!(
        next_frame(&mut out1).await,
        ServerFrame::HeartbeatAck { ts: 11, lan_addrs } if lan_addrs.is_empty()
    ));
    // 宿主机切网刷新局域网地址快照后，下一条心跳必须增量下发新地址，后续稳态心跳归零。
    state
        .lan_addrs
        .update(vec!["192.168.145.43:39771".to_owned()]);
    send_hb(&in1, 12).await;
    assert_eq!(
        next_frame(&mut out1).await,
        ServerFrame::HeartbeatAck {
            ts: 12,
            lan_addrs: vec!["192.168.145.43:39771".to_owned()],
        }
    );
    send_hb(&in1, 13).await;
    assert_eq!(
        next_frame(&mut out1).await,
        ServerFrame::HeartbeatAck {
            ts: 13,
            lan_addrs: Vec::new(),
        }
    );
    let live_seq = pub_hub(&state, HubScope::Settings).await;
    assert!(
        matches!(next_frame(&mut out1).await, ServerFrame::Event { envelope } if envelope.seq == live_seq)
    );
    drop(in1);
    within(c1).await.unwrap();

    let gate = Arc::<SendGate>::default();
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (c2, in2, mut out2, w2) = connect(&state, Some(Arc::clone(&gate)), token, Some(0)).await;
    assert_eq!(w2, live_seq);
    within(gate.entered.notified()).await;
    send_hb(&in2, 99).await;
    gate.release.notify_one();
    let mut before_ack = 0usize;
    while !matches!(
        next_frame(&mut out2).await,
        ServerFrame::HeartbeatAck { ts: 99, .. }
    ) {
        before_ack += 1;
    }
    assert!(before_ack <= 2, "前置事件过多: {before_ack}");
    drop(in2);
    within(c2).await.unwrap();
}

#[tokio::test]
async fn unfocused_or_blurred_client_still_receives_all_text_and_thinking_deltas() {
    use mesh_protocol::{ClientFrame, Command};

    let (_dir, state) = test_app_state().await.unwrap();
    let (_, token) = pair_link(&state, "桌面端").await;
    let session = new_test_session(&state).await;
    let latest = state.store.latest_seq().await.unwrap();

    let (conn, in_tx, mut out_rx, _) = connect(&state, None, token, Some(latest)).await;
    // 模拟桌面端切去别的窗口（blur）或切到另一会话：上报非聚焦状态。
    let focus_frame = ClientFrame::Request {
        id: 42,
        command: Command::SetFocus {
            session_id: None,
            active: false,
            desktop: true,
            stream: mesh_protocol::StreamFilter::All,
        },
    };
    in_tx
        .send(serde_json::to_vec(&focus_frame).unwrap())
        .unwrap();
    assert!(matches!(
        next_frame(&mut out_rx).await,
        ServerFrame::Response { id: 42, .. }
    ));

    // 默认 StreamFilter::All 下即使窗口非聚焦仍完整接收 TextDelta 与 TurnFinished。
    state
        .sessions
        .send_message(&session.id, "核实回复完整性", Vec::new(), false)
        .await
        .unwrap();

    let mut received_text = String::new();
    let mut finished = false;
    for _ in 0..64 {
        let ServerFrame::Event { envelope } = next_frame(&mut out_rx).await else {
            continue;
        };
        match envelope.event {
            Event::TextDelta { text } => received_text.push_str(&text),
            Event::TurnFinished { ok: true, .. } => {
                finished = true;
                break;
            }
            _ => {}
        }
    }
    assert!(finished, "应收到回合结束事件");
    assert!(
        !received_text.is_empty(),
        "StreamFilter::All 下必须完整接收 TextDelta 正文"
    );

    // 切到 StreamFilter::Session("other") 后：跳过非关注会话的 TextDelta，仍保留 TurnFinished 完成通知。
    let filter_other = ClientFrame::Request {
        id: 43,
        command: Command::SetFocus {
            session_id: Some("other".into()),
            active: true,
            desktop: false,
            stream: mesh_protocol::StreamFilter::Session {
                session_id: "other".into(),
            },
        },
    };
    in_tx
        .send(serde_json::to_vec(&filter_other).unwrap())
        .unwrap();
    // 确认里带回已发出的最新序号，此后的事件才按新过滤发出。
    let mut sent = 0;
    let focused = loop {
        match next_frame(&mut out_rx).await {
            ServerFrame::Event { envelope } => sent = sent.max(envelope.seq),
            ServerFrame::Response {
                id: 43,
                result: mesh_protocol::RpcResult::Ok(reply),
            } => break *reply,
            _ => {}
        }
    };
    let latest = state.store.latest_seq().await.unwrap();
    assert!(
        matches!(focused, mesh_protocol::Reply::Focused { seq } if seq >= sent && seq <= latest)
    );

    state
        .sessions
        .send_message(&session.id, "后台会话省流验证", Vec::new(), false)
        .await
        .unwrap();

    let mut skipped_text = String::new();
    let mut skipped_finished = false;
    for _ in 0..64 {
        let ServerFrame::Event { envelope } = next_frame(&mut out_rx).await else {
            continue;
        };
        match envelope.event {
            Event::TextDelta { text } => skipped_text.push_str(&text),
            Event::TurnFinished { ok: true, .. } => {
                skipped_finished = true;
                break;
            }
            _ => {}
        }
    }
    assert!(skipped_finished, "非关注会话仍必须收到 TurnFinished 通知");
    assert!(
        skipped_text.is_empty(),
        "非关注会话的 TextDelta 应被 StreamFilter 过滤，实际收到: {skipped_text}"
    );

    drop(in_tx);
    within(conn).await.unwrap();
}

#[tokio::test]
async fn revoked_set_focus_never_pollutes_and_unattached_link_skips_web_interactive_events()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{Connection, handle_client};
    use crate::gateway::auth::Principal;
    use crate::gateway::stream_sync::OutboundWriter;
    use mesh_protocol::{ClientFrame, Command, EventEnvelope, RpcResult, StreamFilter};
    use tokio::sync::{Semaphore, watch};

    let (_dir, state) = test_app_state().await?;
    let (admin, _) = pair_link(&state, "主端").await;
    let (revoked, _) = pair_link(&state, "已撤端").await;
    state.auth.revoke_link(&admin.id, &revoked.id).await?;

    // 1. 已撤销 Link 发起 SetFocus 必须返回 Unauthorized 且绝不污染 FocusRegistry。
    let (ch, _in_tx, mut out) = TestChannel::pair(None, None);
    let channel: Arc<dyn mesh_transport::Channel> = Arc::from(ch);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    let conn_id = uuid::Uuid::new_v4();
    let conn = Connection {
        conn_id,
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: Some(Principal {
            link_id: revoked.id,
        }),
        cancel_rx,
        inflight: Arc::new(Semaphore::new(8)),
    };
    assert!(
        handle_client(
            &conn,
            ClientFrame::Request {
                id: 7,
                command: Command::SetFocus {
                    session_id: Some("s1".into()),
                    active: true,
                    desktop: true,
                    stream: StreamFilter::None,
                },
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out).await,
        ServerFrame::Response {
            id: 7,
            result: RpcResult::Err(err)
        } if err.code == ErrorCode::Unauthorized
    ));
    assert!(!state.focus.should_skip_body_stream(conn_id, Some("s1")));
    let _ = cancel_tx.send(true);
    writer.abort();
    drop(conn);
    drop(writer);
    let _ = writer_task.await;

    // 2. 已配对连接正常接收全局瞬态 BgTasksChanged 事件。
    let (_, active_token) = pair_link(&state, "旁观端").await;
    let (task, in_tx, mut out_rx, _) = connect(&state, None, active_token, None).await;
    let marker = EventEnvelope {
        seq: 0,
        ts: 2,
        session_id: Some("s1".into()),
        event: Event::BgTasksChanged,
    };
    let _ = state.ephemeral_tx.send(marker.clone());
    assert_eq!(
        next_frame(&mut out_rx).await,
        ServerFrame::Event { envelope: marker }
    );
    drop(in_tx);
    within(task).await?;
    Ok(())
}

#[tokio::test]
async fn force_resync_survives_full_data_queue_and_emits_stream_resync_once_free()
-> Result<(), Box<dyn std::error::Error>> {
    use super::settle_catchup_step;
    use crate::gateway::stream_handshake::SyncCursor;
    use crate::gateway::stream_sync::{CatchupPage, ChildSessionCache, OutboundWriter, SendState};
    use mesh_protocol::EventEnvelope;

    let (_dir, state) = test_app_state().await?;
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, mut out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::from(ch));

    // 先卡住写任务发送第一帧，再用事件填满 data_tx 队列（全确定性，无任何 sleep）。
    let dummy = |seq: u64| ServerFrame::Event {
        envelope: EventEnvelope {
            seq,
            ts: 1,
            session_id: None,
            event: Event::BgTasksChanged,
        },
    };
    assert!(matches!(writer.try_send_data(dummy(1)), SendState::Sent));
    within(gate.entered.notified()).await;
    let mut seq = 2u64;
    while matches!(writer.try_send_data(dummy(seq)), SendState::Sent) {
        seq += 1;
        assert!(seq < 1024, "data_tx 应在有界容量内进入满槽");
    }

    let mut sync = SyncCursor {
        last_sent: 10,
        catchup_until: Some(10),
        force_resync: true,
    };
    let mut catchup = CatchupPage::default();
    catchup.schedule_resync(sync.catchup_until.unwrap_or(sync.last_sent));
    sync.force_resync = false;

    // 1. data_tx 满槽时 drain_resync 返回 done=false；即使 last_sent >= catchup_until 也绝不能清空 pending_resync。
    let mut cache = ChildSessionCache::default();
    let (cursor, alive, done) = catchup
        .step_to(
            &writer,
            &state,
            &mut cache,
            None,
            sync.last_sent,
            sync.catchup_until,
        )
        .await;
    assert_eq!((cursor, alive, done), (10, true, false));
    settle_catchup_step(&mut catchup, &mut sync, cursor, done);
    assert!(
        catchup.has_pending_resync(),
        "data_tx 满槽时不得吞掉待发 StreamResync"
    );
    assert_eq!(sync.catchup_until, Some(10));

    // 2. 放行写任务腾出槽位后，下一轮补齐准确发出 StreamResync 并收敛补齐状态。
    gate.release.notify_one();
    assert!(within(writer.wait_data_capacity()).await);
    let (cursor, alive, done) = catchup
        .step_to(
            &writer,
            &state,
            &mut cache,
            None,
            sync.last_sent,
            sync.catchup_until,
        )
        .await;
    assert_eq!((cursor, alive, done), (10, true, true));
    settle_catchup_step(&mut catchup, &mut sync, cursor, done);
    assert!(!catchup.has_pending_resync());
    assert_eq!(sync.catchup_until, None);

    drop(writer);
    within(writer_task).await?;
    let mut last_frame = None;
    while let Ok(frame) = out_rx.try_recv() {
        last_frame = Some(frame);
    }
    assert_eq!(
        last_frame,
        Some(ServerFrame::StreamResync { latest_seq: 10 })
    );
    Ok(())
}
