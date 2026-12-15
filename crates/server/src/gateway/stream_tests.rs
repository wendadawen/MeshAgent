//! 网关连接握手、异常帧与并发撤权单元测试。

use super::{handle_connection, request_id};
use crate::gateway::tests::{TestChannel, encode_hello, next_frame, pair_link, test_app_state};
use mesh_protocol::{ErrorCode, Event, HubScope, ServerFrame};
use std::sync::Arc;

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
    let conn = Connection {
        conn_id: uuid::Uuid::new_v4(),
        channel: &channel,
        writer: &writer,
        peer: "127.0.0.1:0",
        state: &state,
        principal: None,
        cancel_rx,
        inflight: Arc::new(Semaphore::new(0)),
    };

    assert!(handle_client(
        &conn,
        ClientFrame::Request {
            id: 99,
            command: Command::ListPending,
        },
    ));
    let frame = next_frame(&mut out).await;
    assert!(matches!(
        frame,
        ServerFrame::Response {
            id: 99,
            result: RpcResult::Err(err)
        } if err.code == ErrorCode::RateLimited
    ));
    let _ = cancel_tx.send(true);
    writer.abort();
    drop(conn);
    drop(writer);
    let _ = writer_task.await;
    Ok(())
}
