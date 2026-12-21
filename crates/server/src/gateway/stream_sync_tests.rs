//! 断线补齐、子会话正文过滤与瞬态失败恢复单元测试。

use super::*;
use mesh_protocol::{EventEnvelope, ImageAttachment, QueuedMessage};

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
    };
    let c_hi = mk_env(1, Some(&child.id), delta("hi"));
    let c_tool = mk_env(1, Some(&child.id), tool);
    let c_done = mk_env(1, Some(&child.id), done);
    let p_ok = mk_env(1, Some(&parent.id), delta("ok"));
    assert!(cache.should_skip_for_link(&state, &c_hi).await);
    assert!(cache.should_skip_for_link(&state, &c_tool).await);
    assert!(!cache.should_skip_for_link(&state, &c_done).await);
    assert!(!cache.should_skip_for_link(&state, &p_ok).await);

    let s = &state.store;
    let vis = s.append_event(Some(&parent.id), delta("ok")).await.unwrap();
    // 隐藏子会话正文跨越多个头部扫描页，不能推进 Link 的可见水位。
    let hidden = vec![delta(&"h".repeat(4096)); VISIBLE_SEQ_SCAN_PAGE as usize + 3];
    s.save_session_events(&child, hidden).await.unwrap();
    let big = delta(&"x".repeat(512));
    let huge = s.append_event(Some(&parent.id), big).await.unwrap();
    let got = visible_latest_seq_with_budget(&state, &mut cache, huge.seq, 256)
        .await
        .unwrap();
    assert_eq!(got, vis.seq);
}

#[tokio::test]
async fn ephemeral_forwarder_and_lagged_control_channel_recover_owned_failures() {
    let frames = WebFrames::default();
    let screen = mk_env(
        0,
        Some("s1"),
        Event::WebScreencastFrame {
            tab_id: "o".into(),
            target_url: String::new(),
            title: String::new(),
            image_base64: "s".into(),
            width: 800,
            height: 600,
            frame_id: None,
        },
    );
    assert!(control_events(&frames, Ok(screen)).is_empty());
    let (tx, mut rx) = broadcast::channel(1);
    let tgt = Event::WebTargetsChanged {
        owner_id: "s1".into(),
        active_target_id: Some("t1".into()),
    };
    let _ = tx.send(mk_env(0, Some("s1"), tgt));
    let out = control_events(&frames, rx.recv().await);
    assert!(matches!(out.as_slice(), [e] if matches!(e.event, Event::WebTargetsChanged { .. })));
    let fail = mk_env(
        0,
        Some("s1"),
        Event::WebPreviewFailed {
            tab_id: "tab".into(),
            detail: "断开".into(),
        },
    );
    frames.remember_failure("tab".into(), fail.clone());
    let _ = (tx.send(fail.clone()), tx.send(fail.clone()));
    let lagged = rx.recv().await;
    assert!(matches!(
        lagged,
        Err(broadcast::error::RecvError::Lagged(1))
    ));
    assert!(control_events(&WebFrames::default(), lagged.clone()).is_empty());
    let rec = control_events(&frames, lagged);
    assert!(matches!(rec.as_slice(), [e] if matches!(e.event, Event::WebPreviewFailed { .. })));
    assert!(!frames.forward_control(&rec[0], |_| false));
    assert_eq!(frames.failures(None).len(), 1);
    assert!(frames.forward_control(&rec[0], |_| true));
    assert!(control_events(&frames, Ok(rx.try_recv().unwrap())).is_empty());
    frames.remember_failure("tab".into(), fail.clone());
    assert_eq!(control_events(&frames, Ok(fail.clone())).len(), 1);
    assert!(frames.forward_control(&fail, |_| true));
    assert!(frames.failures(None).is_empty());
}

#[tokio::test]
async fn writer_drains_reliable_data_before_taking_only_the_latest_preview() {
    use crate::gateway::tests::{TestChannel, next_frame};
    let (channel, _, mut out) = TestChannel::pair(None, None);
    let (writer, task) = OutboundWriter::spawn(Arc::from(channel));
    let slots = Arc::new(WebFrames::default());
    writer.set_frames(Some(slots.clone()));
    let image = |n: u32| {
        mk_env(
            0,
            Some("s"),
            Event::WebScreencastFrame {
                tab_id: "tab".into(),
                target_url: String::new(),
                title: String::new(),
                image_base64: n.to_string(),
                width: 800,
                height: 600,
                frame_id: None,
            },
        )
    };
    for n in 1..=100 {
        slots.publish_test_frame(image(n));
    }
    let reliable = ServerFrame::Event {
        envelope: mk_env(
            42,
            Some("s"),
            Event::TextDelta {
                text: "正文".into(),
            },
        ),
    };
    assert!(matches!(
        writer.try_send_data(reliable.clone()),
        SendState::Sent
    ));
    assert_eq!(next_frame(&mut out).await, reliable);
    assert_eq!(
        next_frame(&mut out).await,
        ServerFrame::Event {
            envelope: image(100)
        }
    );
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(out.try_recv().is_err());
}
