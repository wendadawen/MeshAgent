//! 断线补齐页与条数/体积预算、`target_seq` 边界及实时聚焦过滤单元测试。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, HubScope};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::gateway::tests::{
    TestChannel, connect, new_test_child, new_test_session, next_frame, pair_link, test_app_state,
};

type OutRx = mpsc::Receiver<crate::gateway::stream_sync::QueuedDataItem>;

fn test_catchup_writer(cap: usize) -> (OutboundWriter, OutRx, tokio::task::JoinHandle<()>) {
    let (ch, _, _) = TestChannel::pair(None, None);
    let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
    let (tx, rx) = mpsc::channel(cap);
    writer.replace_data_tx_for_test(tx);
    (writer, rx, task)
}

#[test]
fn catchup_budget_stops_on_event_count_and_byte_caps() {
    let env = |text: String| EventEnvelope {
        seq: 1,
        ts: 100,
        session_id: Some("s1".into()),
        event: Event::TextDelta { text },
    };
    let mut count_budget = CatchupBudget::new(2, 1024 * 1024);
    let small = env("ok".into());
    assert!(count_budget.try_consume(&small));
    assert!(count_budget.try_consume(&small));
    assert!(!count_budget.try_consume(&small));

    let mut byte_budget = CatchupBudget::new(100, 128);
    assert!(!byte_budget.try_consume(&env("x".repeat(256))));

    let mut scan_budget = CatchupBudget::new(100, 1024 * 1024).with_max_scanned(2);
    assert!(scan_budget.try_scan());
    assert!(scan_budget.try_scan());
    assert!(!scan_budget.try_scan());
}

#[tokio::test]
async fn interrupted_read_resumes_the_same_page() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let cursor = state.store.latest_seq().await?;
    let expected = cursor + 1;
    let (writer, mut rx, task) = test_catchup_writer(1);
    let mut cache = ChildSessionCache::default();
    let (release, wait) = oneshot::channel();
    let mut page = CatchupPage {
        loading: Some(Box::pin(async move {
            wait.await
                .map_err(|_| StoreError::Query("补齐查询提前释放".into()))?;
            Ok(vec![EventEnvelope {
                seq: expected,
                ts: 0,
                session_id: None,
                event: Event::HubInvalidated {
                    scope: HubScope::Links,
                },
            }])
        })),
        ..Default::default()
    };
    for _ in 0..3 {
        tokio::select! {
            biased;
            _ = page.step(&writer, &state, &mut cache, cursor) => return Err("读取未等回执".into()),
            _ = std::future::ready(()) => {}
        }
    }
    assert!(release.send(()).is_ok());
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        page.step(&writer, &state, &mut cache, cursor),
    )
    .await?;
    assert_eq!(result, (expected, true, true));
    assert!(
        matches!(rx.try_recv()?.frame, ServerFrame::Event { envelope } if envelope.seq == expected)
    );
    assert!(page.loading.is_none());
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn one_free_slot_consumes_a_whole_page_without_rereads()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let mut cursor = state.store.latest_seq().await?;
    let mut expected = Vec::new();
    for _ in 0..CATCHUP_CHUNK_LIMIT + 2 {
        expected.push(
            state
                .store
                .append_event(
                    None,
                    Event::HubInvalidated {
                        scope: HubScope::Settings,
                    },
                )
                .await?
                .seq,
        );
    }
    let (writer, mut rx, task) = test_catchup_writer(1);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage::default();
    for (i, seq) in expected.iter().enumerate() {
        let (next, alive, done) = page.step(&writer, &state, &mut cache, cursor).await;
        assert!(alive);
        assert_eq!(done, i + 1 == expected.len());
        assert_eq!(next, *seq);
        assert_eq!(page.reads, i / CATCHUP_CHUNK_LIMIT as usize + 1);
        if i == 0 {
            assert_eq!(
                page.step(&writer, &state, &mut cache, next).await,
                (next, true, false)
            );
            assert_eq!(page.reads, 1);
        }
        let frame = rx.try_recv()?.frame;
        assert!(matches!(frame, ServerFrame::Event { envelope } if envelope.seq == *seq));
        cursor = next;
    }
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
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
    let (writer, mut rx, task) = test_catchup_writer(64);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage {
        budget: CatchupBudget::new(3, 1024 * 1024),
        ..Default::default()
    };
    let (next, alive, done) = page
        .step_to(&writer, &state, &mut cache, None, cursor, Some(target))
        .await;
    assert!(alive && done);
    assert_eq!(next, target);

    let (mut deltas, mut resyncs) = (0usize, Vec::new());
    while let Ok(item) = rx.try_recv() {
        match item.frame {
            ServerFrame::Event { envelope }
                if matches!(envelope.event, Event::TextDelta { .. }) =>
            {
                deltas += 1
            }
            ServerFrame::StreamResync { latest_seq } => resyncs.push(latest_seq),
            _ => {}
        }
    }
    assert_eq!(deltas, 3, "超出上限后不得继续逐条回放历史正文");
    assert_eq!(resyncs, vec![target], "超出上限必须发送显式 StreamResync");
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn catchup_exceeding_scanned_cap_on_skipped_events_emits_stream_resync()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let cursor = state.store.latest_seq().await?;
    let mut target = cursor;
    for i in 0..8 {
        target = state
            .store
            .append_event(
                Some(&child.id),
                Event::TextDelta {
                    text: format!("child-skip-{i}"),
                },
            )
            .await?
            .seq;
    }

    let (writer, mut rx, task) = test_catchup_writer(16);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage {
        budget: CatchupBudget::new(256, 1024 * 1024).with_max_scanned(4),
        ..Default::default()
    };
    let (next, alive, done) = page
        .step_to(&writer, &state, &mut cache, None, cursor, Some(target))
        .await;
    assert_eq!((next, alive, done), (target, true, true));

    let mut frames = Vec::new();
    while let Ok(item) = rx.try_recv() {
        frames.push(item.frame);
    }
    assert_eq!(
        frames,
        vec![ServerFrame::StreamResync { latest_seq: target }],
        "大量跳过行触发扫描上限后必须发送显式 StreamResync 止损"
    );
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn step_to_respects_target_seq_without_spurious_resync_on_oversized_tail()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let session = new_test_session(&state).await;
    let cursor = state.store.latest_seq().await?;
    let e1 = state
        .store
        .append_event(
            Some(&session.id),
            Event::TextDelta {
                text: "small-1".into(),
            },
        )
        .await?
        .seq;
    let e2 = state
        .store
        .append_event(
            Some(&session.id),
            Event::TextDelta {
                text: "small-2".into(),
            },
        )
        .await?
        .seq;
    // 在 target_seq 之后紧跟一条超单次补齐字节预算的大事件，不得触发虚假 StreamResync。
    let _beyond_target = state
        .store
        .append_event(
            Some(&session.id),
            Event::TextDelta {
                text: "x".repeat(2048),
            },
        )
        .await?
        .seq;

    let (writer, mut rx, task) = test_catchup_writer(16);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage {
        budget: CatchupBudget::new(10, 512),
        ..Default::default()
    };
    let (next, alive, done) = page
        .step_to(&writer, &state, &mut cache, None, cursor, Some(e2))
        .await;
    assert_eq!((next, alive, done), (e2, true, true));
    assert!(!page.has_pending_resync());
    assert!(page.rows.is_empty());

    let mut seqs = Vec::new();
    while let Ok(item) = rx.try_recv() {
        match item.frame {
            ServerFrame::Event { envelope } => seqs.push(envelope.seq),
            ServerFrame::StreamResync { .. } => {
                return Err("越过 target_seq 的后续大事件不得触发虚假 StreamResync".into());
            }
            _ => {}
        }
    }
    assert_eq!(seqs, vec![e1, e2]);
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn ahead_of_server_since_seq_triggers_explicit_stream_resync()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (_, token) = pair_link(&state, "弱网端").await;
    let _session = new_test_session(&state).await;
    let latest = state.store.latest_seq().await?;
    let (task, in_tx, mut out_rx, welcome_seq) =
        connect(&state, None, token, Some(latest + 50)).await;
    assert_eq!(welcome_seq, latest);
    assert_eq!(
        next_frame(&mut out_rx).await,
        ServerFrame::StreamResync { latest_seq: latest }
    );
    drop(in_tx);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn catchup_queries_focus_live_preserves_budget_on_full_and_applies_suppress_notify()
-> Result<(), Box<dyn std::error::Error>> {
    use mesh_protocol::StreamFilter;

    let (_dir, state) = test_app_state().await?;
    let s1 = new_test_session(&state).await;
    let s2 = new_test_session(&state).await;
    let cursor = state.store.latest_seq().await?;
    let e1 = state
        .store
        .append_event(
            Some(&s1.id),
            Event::TextDelta {
                text: "s1-a".into(),
            },
        )
        .await?
        .seq;
    let _e2 = state
        .store
        .append_event(
            Some(&s1.id),
            Event::TextDelta {
                text: "s1-b".into(),
            },
        )
        .await?
        .seq;
    let e3 = state
        .store
        .append_event(Some(&s2.id), Event::TextDelta { text: "s2".into() })
        .await?
        .seq;
    let done_ev = Event::TurnFinished {
        turn_id: "t-catchup".into(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 5,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    };
    let e4 = state.store.append_event(Some(&s2.id), done_ev).await?.seq;

    let (mobile, desktop) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let watch_s1 = StreamFilter::Session {
        session_id: s1.id.clone(),
    };
    let watch_s2 = StreamFilter::Session {
        session_id: s2.id.clone(),
    };
    state
        .focus
        .set(mobile, Some(s1.id.clone()), true, false, watch_s1);
    state
        .focus
        .set(desktop, Some(s2.id.clone()), true, true, StreamFilter::All);

    let (writer, mut rx, task) = test_catchup_writer(1);
    let mut cache = ChildSessionCache::default();
    let mut page = CatchupPage {
        budget: CatchupBudget::new(3, 1024 * 1024),
        ..Default::default()
    };

    // 1. 发出 e1 填满 cap=1，e2 因队列满留队，同页 e2/e3/e4 均未消费。
    assert_eq!(
        page.step_to(&writer, &state, &mut cache, Some(mobile), cursor, Some(e4))
            .await,
        (e1, true, false)
    );
    // 2. 通道满时反复 step_to 不得重复扣减补齐预算。
    for _ in 0..5 {
        assert_eq!(
            page.step_to(&writer, &state, &mut cache, Some(mobile), e1, Some(e4))
                .await,
            (e1, true, false)
        );
    }
    assert_eq!(page.budget.sent_events, 1, "通道满时不得扣减补齐预算");
    let _ = rx.try_recv()?;

    // 3. 动态切换关注 s2 后释放槽位：实时过滤应跳过旧焦点 e2、放行新焦点 e3，且 e4 置位 suppress_notify。
    state
        .focus
        .set(mobile, Some(s2.id.clone()), true, false, watch_s2);
    assert_eq!(
        page.step_to(&writer, &state, &mut cache, Some(mobile), e1, Some(e4))
            .await,
        (e3, true, false)
    );
    assert!(matches!(rx.try_recv()?.frame, ServerFrame::Event { envelope } if envelope.seq == e3));

    assert_eq!(
        page.step_to(&writer, &state, &mut cache, Some(mobile), e3, Some(e4))
            .await,
        (e4, true, true)
    );
    let f4 = rx.try_recv()?.frame;
    assert!(matches!(
        f4,
        ServerFrame::Event { envelope }
            if envelope.seq == e4
                && matches!(envelope.event, Event::TurnFinished { suppress_notify: true, .. })
    ));
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), task).await??;
    Ok(())
}

#[tokio::test]
async fn catchup_counts_full_wire_bytes_before_loading_images()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let s = new_test_session(&state).await;
    let from = state.store.latest_seq().await?;
    let env = state
        .store
        .append_event(
            Some(&s.id),
            Event::UserMessage {
                text: "\u{1b}".repeat(512),
                images: vec![mesh_protocol::ImageAttachment {
                    name: "img".into(),
                    mime_type: "image/png".into(),
                    data_base64: "AAAA".repeat(150),
                }],
                send_key: None,
            },
        )
        .await?;
    let exact = serde_json::to_vec(&ServerFrame::Event {
        envelope: env.clone(),
    })?
    .len();
    let mut cache = ChildSessionCache::default();
    for budget in [exact - 1, exact] {
        let (writer, mut rx, task) = test_catchup_writer(2);
        let mut page = CatchupPage {
            budget: CatchupBudget::new(2, budget),
            ..Default::default()
        };
        let result = page
            .step_to(&writer, &state, &mut cache, None, from, Some(env.seq))
            .await;
        assert_eq!(result, (env.seq, true, true));
        let got = rx.try_recv()?.frame;
        if budget < exact {
            assert_eq!(
                got,
                ServerFrame::StreamResync {
                    latest_seq: env.seq
                }
            );
        } else {
            assert_eq!(
                got,
                ServerFrame::Event {
                    envelope: env.clone()
                }
            );
        }
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), task).await??;
    }
    Ok(())
}
