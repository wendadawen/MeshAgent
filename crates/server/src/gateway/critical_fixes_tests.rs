//! Server Gateway 高危/严重缺陷永久回归单测：
//! - BUG-768: `run_writer` 心跳分支在 `terminal_rx` 关闭后不再二次 poll 触发 panic；
//! - BUG-911: 已吊销/已取消/发送失败的 `StopHub` 绝不触发 Hub 停机；
//! - BUG-912: 紧急控制指令走独立有界信号量通道，不被常规 64 槽慢请求饿死且防滥用；
//! - BUG-766: `FocusRegistry` 按 `link_id` 取代滞留旧连接焦点，避免新连接自身与移动端被误抑制通知。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{
    ClientFrame, Command, ErrorCode, Event, EventEnvelope, HubScope, Reply, RpcResult, ServerFrame,
    StreamFilter,
};
use tokio::sync::{Semaphore, watch};

use crate::gateway::auth::Principal;
use crate::gateway::focus::FocusRegistry;
use crate::gateway::stream::{
    Connection, MAX_EMERGENCY_INFLIGHT_RPCS, handle_client_with_emergency,
};
use crate::gateway::stream_sync::{OutboundWriter, SendState};
use crate::gateway::tests::{
    SendGate, TestChannel, connect, new_test_session, next_frame, pair_link, pub_hub,
    test_app_state, within,
};

fn dummy_event(seq: u64) -> ServerFrame {
    ServerFrame::Event {
        envelope: EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: None,
            event: Event::BgTasksChanged,
        },
    }
}

async fn is_stop_notified(state: &crate::gateway::AppState) -> bool {
    tokio::select! {
        biased;
        _ = state.stop_request.notified() => true,
        _ = std::future::ready(()) => false,
    }
}

async fn send_request(tx: &crate::gateway::tests::TestInput, id: u64, command: Command) {
    let bytes = serde_json::to_vec(&ClientFrame::Request { id, command }).unwrap();
    tx.send_and_wait_processed(bytes).await;
}

async fn recv_turn_finished_suppress(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ServerFrame>,
) -> bool {
    for _ in 0..64 {
        let ServerFrame::Event { envelope } = next_frame(rx).await else {
            continue;
        };
        if let Event::TurnFinished {
            ok: true,
            interrupted: false,
            suppress_notify,
            ..
        } = envelope.event
        {
            return suppress_notify;
        }
    }
    panic!("未收到预期的 TurnFinished 事件");
}

#[tokio::test]
async fn bug768_writer_heartbeat_after_terminal_closed_never_panics() {
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, mut out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::from(ch));

    // 先将写任务停在发送第一帧处，随后写入心跳与后续数据帧并释放 writer（关闭 terminal_rx）。
    assert!(matches!(
        writer.try_send_data(dummy_event(1)),
        SendState::Sent
    ));
    within(gate.entered.notified()).await;

    assert!(writer.try_send_heartbeat_ack(42, Vec::new()));
    assert!(matches!(
        writer.try_send_data(dummy_event(2)),
        SendState::Sent
    ));
    assert!(matches!(
        writer.try_send_data(dummy_event(3)),
        SendState::Sent
    ));
    drop(writer);
    gate.release.notify_one();

    // 修复前：heartbeat 分支 try_recv() 遇到 Closed 未置 terminal_closed=true，
    // 下一轮进入 select! 再次 poll 已完成 oneshot::Receiver 引发 panic。
    within(writer_task).await.unwrap();

    let mut frames = Vec::new();
    while let Ok(frame) = out_rx.try_recv() {
        frames.push(frame);
    }
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0], dummy_event(1));
    assert!(frames.contains(&ServerFrame::HeartbeatAck {
        ts: 42,
        lan_addrs: Vec::new(),
    }));
    assert!(frames.contains(&dummy_event(2)));
    assert!(frames.contains(&dummy_event(3)));
}

#[tokio::test]
async fn bug911_stop_after_reply_does_not_notify_on_failed_send()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    assert!(!state.stop_after_reply(async { false }).await);
    assert!(
        !is_stop_notified(&state).await,
        "写出停机响应失败时不得触发 stop_request"
    );
    Ok(())
}

#[tokio::test]
async fn bug911_revoked_link_stop_hub_bypass_is_blocked_in_flight_and_after_revoke()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (admin, _) = pair_link(&state, "主端").await;
    let (victim, victim_token) = pair_link(&state, "待吊销端").await;

    // 1. 场景 A：发送 StopHub 时写任务阻塞，并发吊销 Link 导致收到 Rejected(Unauthorized) 而非 Reply::Ok。
    let gate = Arc::new(SendGate::default());
    let (conn, in_tx, mut out_rx, _) =
        connect(&state, Some(Arc::clone(&gate)), victim_token, None).await;
    gate.arm_next_event.store(true, Ordering::SeqCst);
    pub_hub(&state, HubScope::Links).await;
    within(gate.entered.notified()).await;

    send_request(&in_tx, 701, Command::StopHub).await;
    assert!(state.auth.revoke_link(&admin.id, &victim.id).await?);
    in_tx.wait_revocation_queued(&state.auth).await;
    gate.release.notify_one();

    assert!(matches!(
        next_frame(&mut out_rx).await,
        ServerFrame::Event { .. }
    ));
    assert!(matches!(
        next_frame(&mut out_rx).await,
        ServerFrame::Rejected { error } if error.code == ErrorCode::Unauthorized
    ));
    within(conn).await?;
    assert!(
        !is_stop_notified(&state).await,
        "已被吊销并收到 Rejected(Unauthorized) 的 Link 绝不得触发 Hub 停机"
    );

    // 2. 场景 B：已吊销 Link 直接调用 StopHub 应返回 Unauthorized 且不触发停机。
    let (ch, _in2, mut out2) = TestChannel::pair(None, None);
    let channel: Arc<dyn mesh_transport::Channel> = Arc::from(ch);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    let conn_obj = Connection {
        conn_id: uuid::Uuid::new_v4(),
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: Some(Principal {
            link_id: victim.id.clone(),
        }),
        cancel_rx,
        inflight: Arc::new(Semaphore::new(4)),
    };
    let emergency = Arc::new(Semaphore::new(4));
    assert!(
        handle_client_with_emergency(
            &conn_obj,
            &emergency,
            ClientFrame::Request {
                id: 702,
                command: Command::StopHub,
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out2).await,
        ServerFrame::Response {
            id: 702,
            result: RpcResult::Err(err),
        } if err.code == ErrorCode::Unauthorized
    ));
    assert!(!is_stop_notified(&state).await);

    // 3. 场景 C：合法 Link 在连接已取消时发送 StopHub，不得触发停机。
    let (ch3, _in3, _out3) = TestChannel::pair(None, None);
    let channel3: Arc<dyn mesh_transport::Channel> = Arc::from(ch3);
    let (cancel_tx3, cancel_rx3) = watch::channel(true);
    let (writer3, writer_task3) = OutboundWriter::spawn(Arc::clone(&channel3));
    let conn3 = Connection {
        conn_id: uuid::Uuid::new_v4(),
        channel: &channel3,
        writer: &writer3,
        peer: "127.0.0.1:0",
        state: &state,
        principal: Some(Principal {
            link_id: admin.id.clone(),
        }),
        cancel_rx: cancel_rx3,
        inflight: Arc::new(Semaphore::new(4)),
    };
    assert!(
        handle_client_with_emergency(
            &conn3,
            &emergency,
            ClientFrame::Request {
                id: 703,
                command: Command::StopHub,
            },
        )
        .await
    );
    let _ = cancel_tx.send(true);
    let _ = cancel_tx3.send(true);
    writer.abort();
    writer3.abort();
    drop(conn_obj);
    drop(conn3);
    drop(writer);
    drop(writer3);
    within(writer_task).await?;
    within(writer_task3).await?;
    assert!(!is_stop_notified(&state).await);
    Ok(())
}

#[tokio::test]
async fn bug912_emergency_controls_bypass_saturated_regular_inflight_and_stay_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (admin, _) = pair_link(&state, "控制端").await;
    let session = new_test_session(&state).await;

    let (ch, _in_tx, mut out_rx) = TestChannel::pair(None, None);
    let channel: Arc<dyn mesh_transport::Channel> = Arc::from(ch);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    // 模拟 64 槽常规 inflight 已完全耗尽（0 可用许可）。
    let conn = Connection {
        conn_id: uuid::Uuid::new_v4(),
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: Some(Principal { link_id: admin.id }),
        cancel_rx,
        inflight: Arc::new(Semaphore::new(0)),
    };
    let emergency = Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS));

    // 1. 常规请求被限流拒绝。
    assert!(
        handle_client_with_emergency(
            &conn,
            &emergency,
            ClientFrame::Request {
                id: 1,
                command: Command::ListPending,
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out_rx).await,
        ServerFrame::Response {
            id: 1,
            result: RpcResult::Err(err),
        } if err.code == ErrorCode::RateLimited
    ));

    // 2. 常规槽满载时 InterruptSession / InterruptSessionAll / StopHub 均立即穿透进入业务分发，不被 RateLimited 饿死。
    for (id, command) in [
        (
            2,
            Command::InterruptSession {
                turn_id: None,
                session_id: session.id.clone(),
            },
        ),
        (
            3,
            Command::InterruptSessionAll {
                turn_id: None,
                session_id: session.id.clone(),
            },
        ),
    ] {
        assert!(
            handle_client_with_emergency(&conn, &emergency, ClientFrame::Request { id, command })
                .await
        );
        assert!(matches!(
            next_frame(&mut out_rx).await,
            ServerFrame::Response {
                id: got_id,
                result: RpcResult::Err(err),
            } if got_id == id && err.code == ErrorCode::SessionIdle
        ));
    }
    assert!(
        handle_client_with_emergency(
            &conn,
            &emergency,
            ClientFrame::Request {
                id: 4,
                command: Command::StopHub,
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out_rx).await,
        ServerFrame::Response {
            id: 4,
            result: RpcResult::Ok(reply),
        } if *reply == Reply::Ok
    ));
    within(state.stop_request.notified()).await;

    // 3. 紧急控制通道本身有界防滥用：全部紧急许可占满后返回 RateLimited。
    let held_permits = emergency
        .acquire_many(MAX_EMERGENCY_INFLIGHT_RPCS as u32)
        .await?;
    for (id, command) in [
        (
            5,
            Command::InterruptSession {
                turn_id: None,
                session_id: session.id.clone(),
            },
        ),
        (
            6,
            Command::InterruptSessionAll {
                turn_id: None,
                session_id: session.id.clone(),
            },
        ),
        (7, Command::StopHub),
    ] {
        assert!(
            handle_client_with_emergency(&conn, &emergency, ClientFrame::Request { id, command })
                .await
        );
        assert!(matches!(
            next_frame(&mut out_rx).await,
            ServerFrame::Response {
                id: got_id,
                result: RpcResult::Err(err),
            } if got_id == id && err.code == ErrorCode::RateLimited
        ));
    }
    drop(held_permits);
    let _ = cancel_tx.send(true);
    writer.abort();
    drop(conn);
    drop(writer);
    within(writer_task).await?;
    Ok(())
}

#[test]
fn bug766_focus_registry_supersedes_stale_conn_by_link_id_and_blocks_resurrection() {
    let reg = FocusRegistry::default();
    let desktop_old = uuid::Uuid::new_v4();
    let desktop_new = uuid::Uuid::new_v4();
    let other_desktop = uuid::Uuid::new_v4();
    let mobile = uuid::Uuid::new_v4();

    reg.register_conn(desktop_old, "desktop-1");
    reg.register_conn(mobile, "mobile-1");
    reg.set_for_link(
        desktop_old,
        "desktop-1",
        Some("s1".into()),
        true,
        true,
        StreamFilter::All,
    );
    reg.set_for_link(
        mobile,
        "mobile-1",
        Some("s2".into()),
        true,
        false,
        StreamFilter::All,
    );
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(desktop_old, Some("s1")));

    // 桌面切链重连：新连接上线时旧连接尚未断开，必须立即清理旧连接焦点，避免误伤新连接自身与移动端。
    reg.register_conn(desktop_new, "desktop-1");
    assert!(!reg.has_other_desktop_viewing(desktop_new, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 排空中的旧连接补发滞后 SetFocus 绝不能复活污染焦点表。
    reg.set_for_link(
        desktop_old,
        "desktop-1",
        Some("s1".into()),
        true,
        true,
        StreamFilter::All,
    );
    assert!(!reg.has_other_desktop_viewing(desktop_new, Some("s1")));
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 新连接上报前台直视 s1 后：新连接自身不自抑，移动端正常被抑制。
    reg.set_for_link(
        desktop_new,
        "desktop-1",
        Some("s1".into()),
        true,
        true,
        StreamFilter::All,
    );
    assert!(!reg.has_other_desktop_viewing(desktop_new, Some("s1")));
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 旧连接最终超时断开时 remove(desktop_old) 不得清除新连接状态。
    reg.remove(desktop_old);
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 另一台独立桌面端（不同 link_id）直视同一会话仍正常互认。
    reg.register_conn(other_desktop, "desktop-2");
    reg.set_for_link(
        other_desktop,
        "desktop-2",
        Some("s1".into()),
        true,
        true,
        StreamFilter::All,
    );
    assert!(reg.has_other_desktop_viewing(desktop_new, Some("s1")));
    assert!(reg.has_other_desktop_viewing(mobile, Some("s1")));

    // 若确认接管的新连接先于旧连接断开，旧连接依旧保持 superseded 不可复活。
    let desktop_old_2 = uuid::Uuid::new_v4();
    let desktop_new_2 = uuid::Uuid::new_v4();
    reg.register_conn(desktop_old_2, "desktop-3");
    reg.register_conn(desktop_new_2, "desktop-3");
    reg.confirm_takeover(desktop_new_2, "desktop-3");
    reg.remove(desktop_new_2);
    reg.set_for_link(
        desktop_old_2,
        "desktop-3",
        Some("s9".into()),
        true,
        true,
        StreamFilter::All,
    );
    assert!(!reg.has_other_desktop_viewing(mobile, Some("s9")));
    reg.remove(desktop_old_2);
}

#[tokio::test]
async fn bug766_desktop_reconnect_does_not_suppress_self_or_mobile_while_old_conn_lingers()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (_, desktop_token) = pair_link(&state, "桌面端").await;
    let (_, mobile_token) = pair_link(&state, "移动端").await;
    let session = new_test_session(&state).await;
    let latest = state.store.latest_seq().await?;

    // 1. 桌面旧连接与移动端同时在线，桌面旧连接前台直视 session。
    let (old_task, old_in, mut old_out, _) =
        connect(&state, None, desktop_token.clone(), Some(latest)).await;
    let (mob_task, mob_in, mut mob_out, _) =
        connect(&state, None, mobile_token, Some(latest)).await;
    send_request(
        &old_in,
        11,
        Command::SetFocus {
            session_id: Some(session.id.clone()),
            active: true,
            desktop: true,
            stream: StreamFilter::All,
        },
    )
    .await;
    assert!(matches!(
        next_frame(&mut old_out).await,
        ServerFrame::Response { id: 11, .. }
    ));

    // 2. 模拟桌面切链重连：旧连接尚未断开（半开/排空），同 Link 新连接上线但尚未上报前台焦点。
    let cur = state.store.latest_seq().await?;
    let (new_task, new_in, mut new_out, _) = connect(&state, None, desktop_token, Some(cur)).await;

    state
        .sessions
        .send_message(&session.id, "重连窗口通知校验", Vec::new(), false)
        .await?;
    assert!(
        !recv_turn_finished_suppress(&mut new_out).await,
        "桌面新连接绝不得被同 Link 旧连接误置 suppress_notify=true"
    );
    assert!(
        !recv_turn_finished_suppress(&mut mob_out).await,
        "桌面旧连接已被新连接取代且新连接未激活时，移动端绝不得被滞留旧连接误置 suppress_notify=true"
    );

    // 3. 新连接上报 active=true 直视该会话后：自身不抑制、移动端抑制；随后旧连接断开不影响新连接。
    send_request(
        &new_in,
        12,
        Command::SetFocus {
            session_id: Some(session.id.clone()),
            active: true,
            desktop: true,
            stream: StreamFilter::All,
        },
    )
    .await;
    loop {
        if matches!(
            next_frame(&mut new_out).await,
            ServerFrame::Response { id: 12, .. }
        ) {
            break;
        }
    }
    drop(old_in);
    within(old_task).await?;

    state
        .sessions
        .send_message(&session.id, "新连接生效校验", Vec::new(), false)
        .await?;
    assert!(!recv_turn_finished_suppress(&mut new_out).await);
    assert!(recv_turn_finished_suppress(&mut mob_out).await);

    drop(new_in);
    drop(mob_in);
    within(new_task).await?;
    within(mob_task).await?;
    Ok(())
}
