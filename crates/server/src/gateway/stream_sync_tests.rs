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

#[tokio::test]
async fn explicitly_watched_child_session_receives_user_message_and_body_stream_live_and_in_catchup()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::Duration;

    use mesh_protocol::{ClientFrame, Command, StreamFilter};
    use tokio::sync::mpsc;

    use crate::gateway::tests::{
        TestChannel, TestInput, connect, new_test_child, new_test_session, next_frame, pair_link,
        test_app_state,
    };

    let (_dir, state) = test_app_state().await?;
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let (_, tok_parent) = pair_link(&state, "父会话端").await;
    let (_, tok_child) = pair_link(&state, "子会话端").await;

    let (t_parent, in_parent, mut out_parent, _) = connect(&state, None, tok_parent, None).await;
    let (t_child, in_child, mut out_child, _) = connect(&state, None, tok_child, None).await;

    let send_focus = |tx: &TestInput, id: u64, sid: &str| {
        let frame = ClientFrame::Request {
            id,
            command: Command::SetFocus {
                session_id: Some(sid.to_owned()),
                active: true,
                desktop: true,
                stream: StreamFilter::Session {
                    session_id: sid.to_owned(),
                },
            },
        };
        tx.send(serde_json::to_vec(&frame).unwrap()).unwrap();
    };
    send_focus(&in_parent, 1, &parent.id);
    assert!(matches!(
        next_frame(&mut out_parent).await,
        ServerFrame::Response { id: 1, .. }
    ));
    send_focus(&in_child, 2, &child.id);
    assert!(matches!(
        next_frame(&mut out_child).await,
        ServerFrame::Response { id: 2, .. }
    ));

    let before_seq = state.store.latest_seq().await?;
    // 真实在子会话里直接提问（走 MockDriver 完整回合）。
    state
        .sessions
        .send_message(&child.id, "子代理直接提问", vec![], false)
        .await?;

    // 1. 显式聚焦子会话的连接必须实时收到该子会话的 UserMessage、TurnStarted、TextDelta 与 TurnFinished。
    let (mut child_saw_user, mut child_saw_text) = (false, false);
    loop {
        let ServerFrame::Event { envelope } = next_frame(&mut out_child).await else {
            return Err("子会话端应收到事件帧".into());
        };
        if envelope.session_id.as_deref() != Some(child.id.as_str()) {
            continue;
        }
        match &envelope.event {
            Event::UserMessage { text, .. } if text == "子代理直接提问" => {
                child_saw_user = true
            }
            Event::TextDelta { text } if !text.is_empty() => child_saw_text = true,
            Event::TurnFinished { ok: true, .. } => break,
            _ => {}
        }
    }
    assert!(child_saw_user, "显式订阅子会话时必须实时收到 UserMessage");
    assert!(child_saw_text, "显式订阅子会话时必须实时收到 TextDelta");

    // 2. 聚焦父会话的连接仍收到子会话 TurnFinished，但绝不收到子会话的 UserMessage 或 TextDelta。
    loop {
        let ServerFrame::Event { envelope } = next_frame(&mut out_parent).await else {
            return Err("父会话端应收到事件帧".into());
        };
        if envelope.session_id.as_deref() != Some(child.id.as_str()) {
            continue;
        }
        assert!(
            !is_heavy_session_body_event(&envelope.event),
            "未聚焦子会话的连接仍应跳过子会话重正文事件: {:?}",
            envelope.event
        );
        if matches!(envelope.event, Event::TurnFinished { ok: true, .. }) {
            break;
        }
    }
    let after_turn1_seq = state.store.latest_seq().await?;

    // 3. 切回父会话后，原连接立即停止接收该子会话的 UserMessage 与 TextDelta。
    send_focus(&in_child, 3, &parent.id);
    loop {
        if matches!(
            next_frame(&mut out_child).await,
            ServerFrame::Response { id: 3, .. }
        ) {
            break;
        }
    }
    state
        .sessions
        .send_message(&child.id, "离开后提问", vec![], false)
        .await?;
    loop {
        let ServerFrame::Event { envelope } = next_frame(&mut out_child).await else {
            return Err("切回父会话后应收到控制事件帧".into());
        };
        if envelope.session_id.as_deref() != Some(child.id.as_str()) {
            continue;
        }
        assert!(
            !is_heavy_session_body_event(&envelope.event),
            "离开子会话后不应再收到子会话重正文事件: {:?}",
            envelope.event
        );
        if matches!(envelope.event, Event::TurnFinished { ok: true, .. }) {
            break;
        }
    }

    // 4. CatchupPage 补齐路径同样按实时 focus 放行显式聚焦的子会话 UserMessage 与正文流。
    let catchup_conn = uuid::Uuid::new_v4();
    state.focus.set(
        catchup_conn,
        Some(child.id.clone()),
        true,
        true,
        StreamFilter::Session {
            session_id: child.id.clone(),
        },
    );
    let (ch, _, _) = TestChannel::pair(None, None);
    let (mut writer, w_task) = OutboundWriter::spawn(Arc::from(ch));
    let (tx, mut rx) = mpsc::channel(64);
    writer.replace_data_tx_for_test(tx);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage::default();
    let mut cursor = before_seq;
    loop {
        let (next_cursor, alive, done) = page
            .step_to(
                &writer,
                &state,
                &mut cache,
                Some(catchup_conn),
                cursor,
                Some(after_turn1_seq),
            )
            .await;
        assert!(alive);
        cursor = next_cursor;
        if done {
            break;
        }
    }
    let (mut catchup_user, mut catchup_text) = (false, false);
    while let Ok(item) = rx.try_recv() {
        if let ServerFrame::Event { envelope } = item.frame
            && envelope.session_id.as_deref() == Some(child.id.as_str())
        {
            if matches!(&envelope.event, Event::UserMessage { text, .. } if text == "子代理直接提问")
            {
                catchup_user = true;
            }
            if matches!(&envelope.event, Event::TextDelta { text } if !text.is_empty()) {
                catchup_text = true;
            }
        }
    }
    assert!(
        catchup_user,
        "补齐路径在显式订阅子会话时必须放行 UserMessage"
    );
    assert!(catchup_text, "补齐路径在显式订阅子会话时必须放行 TextDelta");

    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), w_task).await??;
    drop(in_parent);
    drop(in_child);
    tokio::time::timeout(Duration::from_secs(2), t_parent).await??;
    tokio::time::timeout(Duration::from_secs(2), t_child).await??;
    Ok(())
}
