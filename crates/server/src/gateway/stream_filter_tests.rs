//! 补齐上限回退与显式 `StreamResync` 单元测试。

use std::sync::Arc;

use mesh_protocol::{Event, EventEnvelope, ServerFrame};
use tokio::sync::mpsc;

use super::CatchupBudget;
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
async fn catchup_exceeding_cap_emits_explicit_stream_resync()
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

    let mut events = Vec::new();
    let mut resync_seqs = Vec::new();
    while let Ok((frame, _)) = rx.try_recv() {
        match frame {
            ServerFrame::Event { envelope } => events.push(envelope),
            ServerFrame::StreamResync { latest_seq } => resync_seqs.push(latest_seq),
            _ => {}
        }
    }
    let delta_count = events
        .iter()
        .filter(|e| matches!(e.event, Event::TextDelta { .. }))
        .count();
    assert_eq!(delta_count, 3, "超出上限后不得继续逐条回放历史正文");
    assert_eq!(
        resync_seqs,
        vec![target],
        "超出上限必须发送显式 StreamResync"
    );
    drop(writer);
    tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn ahead_of_server_since_seq_triggers_explicit_stream_resync()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::gateway::stream::handle_connection;
    use crate::gateway::tests::{encode_hello, next_frame, pair_link};

    let (_dir, state) = test_app_state().await?;
    let (_, token) = pair_link(&state, "弱网端").await;
    let _session = new_test_session(&state).await;
    let latest = state.store.latest_seq().await?;
    let (ch, in_tx, mut out_rx) = TestChannel::pair(None, None);
    let task = tokio::spawn(handle_connection(ch, Arc::clone(&state)));
    in_tx.send(encode_hello(Some(token), Some(latest + 50)))?;
    let welcome = next_frame(&mut out_rx).await;
    assert!(matches!(welcome, ServerFrame::Welcome { latest_seq, .. } if latest_seq == latest));

    let resync = next_frame(&mut out_rx).await;
    assert_eq!(resync, ServerFrame::StreamResync { latest_seq: latest });

    drop(in_tx);
    tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
    Ok(())
}
