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
