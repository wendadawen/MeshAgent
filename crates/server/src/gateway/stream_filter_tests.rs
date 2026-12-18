//! 补齐上限回退与非聚焦顶层会话正文过滤单元测试。

use std::collections::HashSet;
use std::sync::Arc;

use mesh_protocol::{
    ApprovalRequest, CollabTurn, CollabTurnStatus, Event, EventEnvelope, HubScope, QuestionItem,
    QuestionRequest, ServerFrame, StreamChannel,
};
use tokio::sync::mpsc;

use super::{CatchupBudget, FocusFilter, is_stream_delta_event};
use crate::gateway::stream_sync::{CatchupPage, ChildSessionCache, OutboundWriter};
use crate::gateway::tests::{TestChannel, new_test_session, test_app_state};

fn env(seq: u64, sid: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq,
        ts: 100,
        session_id: sid.map(str::to_owned),
        event,
    }
}

#[test]
fn catchup_budget_stops_on_event_count_and_byte_caps() {
    let mut count_budget = CatchupBudget::new(2, 1024 * 1024);
    let small = env(1, Some("s1"), Event::TextDelta { text: "ok".into() });
    assert!(count_budget.try_consume(&small));
    assert!(count_budget.try_consume(&small));
    assert!(!count_budget.try_consume(&small));

    let mut byte_budget = CatchupBudget::new(100, 128);
    let big = env(
        1,
        Some("s1"),
        Event::TextDelta {
            text: "x".repeat(256),
        },
    );
    assert!(!byte_budget.try_consume(&big));
}

#[tokio::test]
async fn catchup_exceeding_cap_falls_back_to_snapshot_resync()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let session = new_test_session(&state).await;
    let cursor = state.store.latest_seq().await?;
    let mut target = cursor;
    for i in 0..8 {
        target = state
            .store
            .append_event(
                Some(&session.id),
                Event::TextDelta {
                    text: format!("delta-{i}-{}", "a".repeat(64)),
                },
            )
            .await?
            .seq;
    }

    let (ch, _, _) = TestChannel::pair(None, None);
    let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
    let (tx, mut rx) = mpsc::channel(64);
    writer.data_tx = tx;
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage::with_budget(CatchupBudget::new(3, 1024 * 1024));
    let (next, alive, done) = page
        .step_to(&writer, &state, &mut cache, cursor, Some(target))
        .await;
    assert!(alive && done);
    assert_eq!(next, target);

    let mut frames = Vec::new();
    while let Ok((frame, _)) = rx.try_recv() {
        if let ServerFrame::Event { envelope } = frame {
            frames.push(envelope);
        }
    }
    let delta_count = frames
        .iter()
        .filter(|e| matches!(e.event, Event::TextDelta { .. }))
        .count();
    assert_eq!(delta_count, 3, "超出上限后不得继续逐条回放历史正文");
    assert!(frames.iter().any(|e| matches!(
        &e.event,
        Event::SessionUpdated { session: s } if s.id == session.id
    )));
    assert!(frames.iter().any(|e| {
        e.seq == target
            && matches!(
                e.event,
                Event::HubInvalidated {
                    scope: HubScope::Settings
                }
            )
    }));
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn ahead_of_server_since_seq_triggers_resync_without_replay()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::gateway::stream::handle_connection;
    use crate::gateway::tests::{encode_hello, next_frame, pair_link};

    let (_dir, state) = test_app_state().await?;
    let (_, token) = pair_link(&state, "弱网端").await;
    let session = new_test_session(&state).await;
    let latest = state.store.latest_seq().await?;
    let (ch, in_tx, mut out_rx) = TestChannel::pair(None, None);
    let task = tokio::spawn(handle_connection(ch, Arc::clone(&state)));
    in_tx.send(encode_hello(Some(token), Some(latest + 50)))?;
    let welcome = next_frame(&mut out_rx).await;
    assert!(matches!(welcome, ServerFrame::Welcome { latest_seq, .. } if latest_seq == latest));

    let mut saw_session = false;
    let mut saw_marker = false;
    for _ in 0..8 {
        if let ServerFrame::Event { envelope } = next_frame(&mut out_rx).await {
            if matches!(&envelope.event, Event::SessionUpdated { session: s } if s.id == session.id)
            {
                saw_session = true;
            }
            if envelope.seq == latest
                && matches!(
                    envelope.event,
                    Event::HubInvalidated {
                        scope: HubScope::Settings
                    }
                )
            {
                saw_marker = true;
                break;
            }
        }
    }
    assert!(saw_session && saw_marker);
    drop(in_tx);
    tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn non_focused_top_level_filters_deltas_only_and_keeps_control_events()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let focused = new_test_session(&state).await;
    let other = new_test_session(&state).await;

    // 默认未聚焦时保持兼容：顶层正文直通。
    let mut cache = ChildSessionCache::default();
    let other_delta = env(1, Some(&other.id), Event::TextDelta { text: "hi".into() });
    assert!(!cache.should_skip_for_link(&state, &other_delta).await);

    // 显式聚焦 focused 会话后，other 的纯流式正文被过滤，focused 正常直通。
    cache.set_focused(Some(focused.id.clone()));
    let focused_delta = env(2, Some(&focused.id), Event::TextDelta { text: "ok".into() });
    let other_think = env(
        3,
        Some(&other.id),
        Event::ThinkingDelta {
            text: "think".into(),
        },
    );
    let other_rollback = env(
        4,
        Some(&other.id),
        Event::StreamRollback {
            channel: StreamChannel::Text,
            chars: 2,
        },
    );
    assert!(!cache.should_skip_for_link(&state, &focused_delta).await);
    assert!(cache.should_skip_for_link(&state, &other_delta).await);
    assert!(cache.should_skip_for_link(&state, &other_think).await);
    assert!(cache.should_skip_for_link(&state, &other_rollback).await);

    // 非聚焦顶层会话的所有轻量状态/审批/提问/协作/全局失效事件必须 100% 保留。
    let kept_events = vec![
        env(
            5,
            Some(&other.id),
            Event::SessionUpdated {
                session: Box::new(other.clone()),
            },
        ),
        env(
            6,
            Some(&other.id),
            Event::ApprovalRequested {
                request: ApprovalRequest {
                    id: "ap-1".into(),
                    session_id: other.id.clone(),
                    tool_name: "shell".into(),
                    summary: "ls".into(),
                    detail: None,
                    created_at: 1,
                },
            },
        ),
        env(
            7,
            Some(&other.id),
            Event::ApprovalResolved {
                approval_id: "ap-1".into(),
                decision: mesh_protocol::ApprovalDecision::Allow,
            },
        ),
        env(
            8,
            Some(&other.id),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "q-1".into(),
                    session_id: other.id.clone(),
                    items: vec![QuestionItem {
                        id: "i1".into(),
                        prompt: "确认?".into(),
                        options: Vec::new(),
                        multi_select: false,
                    }],
                    deferred: false,
                    awaiting_parent: false,
                    created_at: 1,
                },
            },
        ),
        env(
            9,
            Some(&other.id),
            Event::QuestionResolved {
                question_id: "q-1".into(),
                answer: "是".into(),
                resolved_by: mesh_protocol::DecisionActor::Human,
            },
        ),
        env(
            10,
            Some(&other.id),
            Event::TurnStarted {
                turn_id: "t-1".into(),
                kind: mesh_protocol::TurnKind::Chat,
            },
        ),
        env(
            11,
            Some(&other.id),
            Event::TurnFinished {
                turn_id: "t-1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
            },
        ),
        env(
            12,
            Some(&other.id),
            Event::CollabTurnUpdated {
                turn: CollabTurn {
                    turn_id: "ct-1".into(),
                    parent_id: other.id.clone(),
                    child_id: "c-1".into(),
                    round: 1,
                    status: CollabTurnStatus::Done,
                    start_seq: None,
                    end_seq: None,
                    summary: None,
                    error: None,
                    handled_at: None,
                    created_at: 1,
                    finished_at: Some(2),
                },
            },
        ),
        env(
            13,
            None,
            Event::HubInvalidated {
                scope: HubScope::Links,
            },
        ),
    ];
    for e in &kept_events {
        assert!(!is_stream_delta_event(&e.event));
        assert!(!cache.should_skip_for_link(&state, e).await);
    }

    // 显式订阅集合放行集合内会话，拦截集合外会话正文。
    cache.set_focused(None);
    cache.set_subscribed(Some(HashSet::from([other.id.clone()])));
    assert!(!cache.should_skip_for_link(&state, &other_delta).await);
    assert!(cache.should_skip_for_link(&state, &focused_delta).await);
    let mut filter = FocusFilter::default();
    assert!(!filter.is_active());
    filter.set_focused(Some("s1".into()));
    assert!(filter.allows_delta("s1") && !filter.allows_delta("s2"));
    Ok(())
}
