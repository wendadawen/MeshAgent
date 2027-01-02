//! `OutboundWriter` 估算字节预算背压与断连解锁单测。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{Event, EventEnvelope, ServerFrame};

use super::{OutboundWriter, SendState};
use crate::gateway::tests::{SendGate, TestChannel, within};

fn text_event(seq: u64, len: usize) -> ServerFrame {
    ServerFrame::Event {
        envelope: EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: Some("s1".into()),
            event: Event::TextDelta {
                text: "a".repeat(len),
            },
        },
    }
}

#[tokio::test]
async fn byte_budget_backpressures_large_frames_and_allows_single_oversized_frame() {
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, mut out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    let (writer, task) = OutboundWriter::spawn_with_budget(Arc::from(ch), 1024);

    // 第一帧即超出字节预算（空队列）必须直通不死锁，占满全部预算。
    assert!(matches!(
        writer.try_send_data(text_event(1, 2048)),
        SendState::Sent
    ));
    within(gate.entered.notified()).await;
    assert!(matches!(
        writer.try_send_data(text_event(2, 256)),
        SendState::Full
    ));
    assert!(!writer.has_data_capacity());

    // 写任务放行后释放字节预算，wait_data_capacity 唤醒并允许后续帧写入。
    gate.release.notify_one();
    assert!(within(writer.wait_data_capacity()).await);
    assert!(matches!(
        writer.try_send_data(text_event(2, 256)),
        SendState::Sent
    ));
    drop(writer);
    within(task).await.unwrap();
    assert!(out_rx.try_recv().is_ok());
    assert!(out_rx.try_recv().is_ok());
}

#[tokio::test]
async fn abort_closes_byte_budget_and_unblocks_waiting_sender() {
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, _out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    let (writer, task) = OutboundWriter::spawn_with_budget(Arc::from(ch), 512);

    assert!(matches!(
        writer.try_send_data(text_event(1, 512)),
        SendState::Sent
    ));
    within(gate.entered.notified()).await;
    let waiter = {
        let w = writer.clone();
        tokio::spawn(async move { w.send_data(text_event(2, 512)).await })
    };
    writer.abort();
    gate.release.notify_one();
    assert!(!within(waiter).await.unwrap());
    within(task).await.unwrap();
}

#[tokio::test]
async fn small_frame_never_clears_or_shrinks_large_blocked_bytes() {
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, _out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    // 预算 2048，先占 1000（剩余 1048）。
    let (writer, task) = OutboundWriter::spawn_with_budget(Arc::from(ch), 2048);
    writer
        .try_reserve_data(1000)
        .ok()
        .unwrap()
        .send(text_event(1, 64));
    within(gate.entered.notified()).await;

    // 1. 大帧 1500 撞预算失败 -> data_blocked_bytes = 1500。
    assert!(writer.try_reserve_data(1500).is_err());
    assert!(!writer.has_data_capacity());

    // 2. 小帧 200 成功发送 -> 不得清零 1500，has_data_capacity 仍为 false（防主循环自旋）。
    assert!(matches!(
        writer.try_send_data(text_event(2, 96)),
        SendState::Sent
    ));
    assert!(!writer.has_data_capacity());
    assert_eq!(writer.data_blocked_bytes.load(Ordering::Acquire), 1500);

    // 3. 小帧 900 撞预算失败 -> 不得把 1500 缩写成 900。
    assert!(writer.try_reserve_data(900).is_err());
    assert_eq!(writer.data_blocked_bytes.load(Ordering::Acquire), 1500);

    gate.release.notify_one();
    assert!(within(writer.wait_data_capacity()).await);
    assert_eq!(writer.data_blocked_bytes.load(Ordering::Acquire), 0);
    drop(writer);
    within(task).await.unwrap();
}

#[tokio::test]
async fn dropping_budget_permit_always_notifies_wait_data_capacity() {
    let gate = Arc::new(SendGate::default());
    gate.arm_next_event.store(true, Ordering::SeqCst);
    let (ch, _in_tx, _out_rx) = TestChannel::pair(Some(Arc::clone(&gate)), None);
    let (writer, task) = OutboundWriter::spawn_with_budget(Arc::from(ch), 1024);

    // 先手动持有一份占满 1024 的 RAII 预算许可，模拟 send_data 获批后被取消/发送失败。
    let raw = Arc::clone(&writer.data_budget)
        .try_acquire_many_owned(1024)
        .unwrap();
    let held = writer.budget_permit(raw);
    assert!(writer.try_reserve_data(512).is_err());
    assert!(!writer.has_data_capacity());

    let wait_task = {
        let w = writer.clone();
        tokio::spawn(async move { w.wait_data_capacity().await })
    };
    tokio::task::yield_now().await;
    // 提前丢弃许可必须自动唤醒 wait_data_capacity。
    drop(held);
    assert!(within(wait_task).await.unwrap());
    drop(writer);
    within(task).await.unwrap();
}

#[test]
fn heavy_read_commands_include_workspace_search_and_git_graph() {
    use mesh_protocol::Command;

    assert!(super::is_heavy_read_command(
        &Command::WorkspaceSearchFiles {
            session_id: "s1".into(),
            query: "foo".into(),
        }
    ));
    assert!(super::is_heavy_read_command(&Command::WorkspaceGitGraph {
        session_id: "s1".into(),
        limit: Some(100),
        branch: None,
        search: None,
        base_ref: None,
    }));
    assert!(!super::is_heavy_read_command(&Command::ListSessions {
        include_archived: false,
    }));
}

#[tokio::test]
async fn heavy_reads_fail_fast_without_starving_control_requests()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::gateway::auth::Principal;
    use crate::gateway::focus::{LINK_MAX_HEAVY_INFLIGHT_RPCS, LINK_MAX_INFLIGHT_RPCS};
    use crate::gateway::stream::{Connection, MAX_EMERGENCY_INFLIGHT_RPCS, handle_client_inner};
    use crate::gateway::tests::{next_frame, pair_link, test_app_state};
    use mesh_protocol::{
        ApprovalDecision, ClientFrame, Command, ErrorCode, RpcResult, StreamFilter,
    };
    use tokio::sync::{Semaphore, watch};

    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "并发端").await;
    let (ch, _in_tx, mut out) = TestChannel::pair(None, None);
    let channel: Arc<dyn mesh_transport::Channel> = Arc::from(ch);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (writer, writer_task) = OutboundWriter::spawn(Arc::clone(&channel));
    let conn_id = uuid::Uuid::new_v4();
    let _reg = state
        .focus
        .register_conn(conn_id, &link.id)
        .ok_or("注册测试连接失败")?;
    let conn = Connection {
        conn_id,
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: Some(Principal { link_id: link.id }),
        cancel_rx,
        inflight: Arc::new(Semaphore::new(LINK_MAX_INFLIGHT_RPCS)),
    };
    let emergency = Arc::new(Semaphore::new(MAX_EMERGENCY_INFLIGHT_RPCS));
    let heavy = Arc::new(Semaphore::new(LINK_MAX_HEAVY_INFLIGHT_RPCS));
    let held = Arc::clone(&heavy)
        .acquire_many_owned(LINK_MAX_HEAVY_INFLIGHT_RPCS as u32)
        .await?;

    // 重读打满时连续 64 个重读均立即返 RateLimited，绝不占用常规 inflight 槽位。
    for id in 1..=64u64 {
        let cmd = Command::WorkspaceSearchFiles {
            session_id: "s1".into(),
            query: "q".into(),
        };
        assert!(
            handle_client_inner(
                &conn,
                &emergency,
                &heavy,
                0,
                ClientFrame::Request { id, command: cmd },
            )
            .await
        );
        assert!(matches!(
            next_frame(&mut out).await,
            ServerFrame::Response {
                id: rid,
                result: RpcResult::Err(err)
            } if rid == id && err.code == ErrorCode::RateLimited
        ));
    }
    assert_eq!(conn.inflight.available_permits(), LINK_MAX_INFLIGHT_RPCS);

    // 同连接控制面请求（SetFocus 与 RespondApproval）仍立即放行，不被重读饿死。
    let focus = Command::SetFocus {
        session_id: Some("s1".into()),
        active: true,
        desktop: true,
        stream: StreamFilter::All,
    };
    assert!(
        handle_client_inner(
            &conn,
            &emergency,
            &heavy,
            0,
            ClientFrame::Request {
                id: 200,
                command: focus,
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out).await,
        ServerFrame::Response {
            id: 200,
            result: RpcResult::Ok(_)
        }
    ));
    let approve = Command::RespondApproval {
        session_id: "s1".into(),
        approval_id: "a1".into(),
        decision: ApprovalDecision::Allow,
        reason: None,
        idempotency_key: None,
    };
    assert!(
        handle_client_inner(
            &conn,
            &emergency,
            &heavy,
            0,
            ClientFrame::Request {
                id: 201,
                command: approve,
            },
        )
        .await
    );
    assert!(!matches!(
        next_frame(&mut out).await,
        ServerFrame::Response {
            result: RpcResult::Err(err),
            ..
        } if err.code == ErrorCode::RateLimited
    ));

    // 释放重读许可后重读恢复分发；常规 inflight 耗尽拒绝重读时不泄漏 heavy 许可。
    drop(held);
    let search = Command::WorkspaceSearchFiles {
        session_id: "s1".into(),
        query: "q".into(),
    };
    assert!(
        handle_client_inner(
            &conn,
            &emergency,
            &heavy,
            0,
            ClientFrame::Request {
                id: 202,
                command: search.clone(),
            },
        )
        .await
    );
    assert!(!matches!(
        next_frame(&mut out).await,
        ServerFrame::Response {
            result: RpcResult::Err(err),
            ..
        } if err.code == ErrorCode::RateLimited
    ));
    // 确定性等待 id=202 后台任务归还 heavy 许可，再验证常规 inflight 耗尽时不泄漏。
    let all_heavy =
        within(Arc::clone(&heavy).acquire_many_owned(LINK_MAX_HEAVY_INFLIGHT_RPCS as u32)).await?;
    drop(all_heavy);
    let _drain = Arc::clone(&conn.inflight)
        .acquire_many_owned(LINK_MAX_INFLIGHT_RPCS as u32)
        .await?;
    assert!(
        handle_client_inner(
            &conn,
            &emergency,
            &heavy,
            0,
            ClientFrame::Request {
                id: 203,
                command: search,
            },
        )
        .await
    );
    assert!(matches!(
        next_frame(&mut out).await,
        ServerFrame::Response {
            id: 203,
            result: RpcResult::Err(err)
        } if err.code == ErrorCode::RateLimited
    ));
    assert_eq!(heavy.available_permits(), LINK_MAX_HEAVY_INFLIGHT_RPCS);
    let _ = cancel_tx.send(true);
    writer.abort();
    drop(conn);
    drop(writer);
    let _ = writer_task.await;
    Ok(())
}
