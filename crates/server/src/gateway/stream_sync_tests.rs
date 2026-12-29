//! 断线补齐、子会话正文过滤与瞬态失败恢复单元测试。

use super::*;
use mesh_protocol::{ErrorCode, EventEnvelope, ImageAttachment, QueuedMessage, RpcResult};

fn mk_env(seq: u64, sid: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq,
        ts: 1,
        session_id: sid.map(str::to_owned),
        event,
    }
}

#[test]
fn oversized_queue_response_and_events_follow_frame_budget() {
    let img = ImageAttachment {
        name: "图.png".into(),
        mime_type: "image/png".into(),
        data_base64: "a".repeat(1024),
    };
    let msg = QueuedMessage {
        id: "q".into(),
        text: "正文".into(),
        queued_at: 2,
        images: vec![img],
    };
    let ev_frame = |event| ServerFrame::Event {
        envelope: mk_env(47, None, event),
    };
    let bytes = fit_frame(
        ev_frame(Event::QueueUpdated {
            queue: vec![msg],
            held: false,
        }),
        512,
        true,
    )
    .unwrap()
    .unwrap();
    let ServerFrame::Event { envelope } = serde_json::from_slice(&bytes).unwrap() else {
        unreachable!()
    };
    let Event::QueueUpdated { queue, .. } = envelope.event else {
        unreachable!()
    };
    assert_eq!(envelope.seq, 47);
    assert!(queue[0].images[0].name == "图.png" && queue[0].images[0].data_base64.is_empty());
    assert!(
        fit_frame(ev_frame(Event::BgTasksChanged), 1, true)
            .unwrap()
            .is_none()
    );
    // 无法在单帧内放下的超长正文，降级为显式 StreamResync 而非静默吞帧。
    let resync_bytes = fit_frame(
        ev_frame(Event::TextDelta {
            text: "a".repeat(1024),
        }),
        128,
        true,
    )
    .unwrap()
    .unwrap();
    let decoded_resync: ServerFrame = serde_json::from_slice(&resync_bytes).unwrap();
    assert!(matches!(
        decoded_resync,
        ServerFrame::StreamResync { latest_seq: 47 }
    ));

    let resp = ServerFrame::Response {
        id: 92,
        result: RpcResult::Err(ErrorPayload::new(ErrorCode::Storage, "\0".repeat(128))),
    };
    let bytes = fit_frame(resp, 256, true).unwrap().unwrap();
    let decoded: ServerFrame = serde_json::from_slice(&bytes).unwrap();
    assert!(
        matches!(decoded, ServerFrame::Response { id: 92, result: RpcResult::Err(e) } if e.code == ErrorCode::Workspace && e.detail == "响应内容超过单帧传输上限")
    );
}

#[tokio::test]
async fn child_session_heavy_body_events_are_skipped_while_control_and_top_level_pass() {
    use crate::gateway::tests::{new_test_child, new_test_session, test_app_state};

    let (_dir, state) = test_app_state().await.unwrap();
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let mut cache = ChildSessionCache::default();
    let delta = |t: &str| Event::TextDelta { text: t.into() };
    let tool = Event::ToolFinished {
        call_id: "c1".into(),
        ok: true,
        output_summary: "big".into(),
        input_summary: None,
    };
    let done = Event::TurnFinished {
        turn_id: "t1".into(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 10,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
    };
    let c_hi = mk_env(1, Some(&child.id), delta("hi"));
    let c_tool = mk_env(1, Some(&child.id), tool);
    let c_done = mk_env(1, Some(&child.id), done);
    let p_ok = mk_env(1, Some(&parent.id), delta("ok"));
    assert!(cache.should_skip_for_link(&state, &c_hi).await.unwrap());
    assert!(cache.should_skip_for_link(&state, &c_tool).await.unwrap());
    assert!(!cache.should_skip_for_link(&state, &c_done).await.unwrap());
    assert!(!cache.should_skip_for_link(&state, &p_ok).await.unwrap());
    // 未知/已删除会话走 fail-open，绝不把未知会话误当子会话静默吞正文。
    let missing_env = mk_env(2, Some("nonexistent-session-id"), delta("keep"));
    assert!(
        !cache
            .should_skip_for_link(&state, &missing_env)
            .await
            .unwrap()
    );

    let s = &state.store;
    let vis = s.append_event(Some(&parent.id), delta("ok")).await.unwrap();
    // 即使尾部存在超过旧 2048 条上限的海量子会话正文，SQL 层直接过滤，仍精确返回顶层可见水位。
    let hidden = vec![delta(&"h".repeat(128)); 2100];
    s.save_session_events(&child, hidden).await.unwrap();
    let tail_child_seq = s.latest_seq().await.unwrap();
    assert_eq!(
        visible_latest_seq_with_budget(&state, &mut cache, tail_child_seq, 256)
            .await
            .unwrap(),
        VisibleLatest::Seq(vis.seq)
    );

    // 尾部存在超单帧预算的可见父事件（即使其后仍有不可见子事件）时，
    // 必须显式返回 `Oversized(huge.seq)`，绝不静默跳回 `vis.seq` 吞帧。
    let big = delta(&"x".repeat(512));
    let huge = s.append_event(Some(&parent.id), big).await.unwrap();
    let after_child = s
        .append_event(Some(&child.id), delta("tail-child"))
        .await
        .unwrap();
    let got = visible_latest_seq_with_budget(&state, &mut cache, after_child.seq, 256)
        .await
        .unwrap();
    assert_eq!(got, VisibleLatest::Oversized(huge.seq));
    // 缓存命中时返回同一结果，且与 `(top_seq, budget)` 对齐。
    assert_eq!(
        *state.visible_latest_cache.lock().await,
        Some((huge.seq, 256, VisibleLatest::Oversized(huge.seq)))
    );
    assert_eq!(
        visible_latest_seq_with_budget(&state, &mut cache, after_child.seq, 256)
            .await
            .unwrap(),
        VisibleLatest::Oversized(huge.seq)
    );
}
