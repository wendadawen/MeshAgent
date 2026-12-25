//! 连接私有的补齐页与条数/体积预算。允许查询和归属检查被抢占，实际出队与推进游标之间没有 await。

use std::collections::VecDeque;

use futures_util::future::BoxFuture;
use mesh_protocol::{EventEnvelope, ServerFrame};
use tokio::sync::mpsc::error::TrySendError;

use super::{
    AppState, CATCHUP_CHUNK_LIMIT, ChildSessionCache, OutboundWriter, is_stream_body_event,
    serialized_len,
};
use crate::storage::StoreError;

/// 单次断线补齐允许逐条回放的最大事件数，超出后发送显式 `StreamResync`。
const CATCHUP_MAX_EVENTS: usize = 256;
/// 单次断线补齐允许逐条回放的最大序列化字节数（1 MiB），防止弱网/中继通道被历史正文淹没。
const CATCHUP_MAX_BYTES: usize = 1024 * 1024;

/// 单次补齐过程的条数与体积预算追踪器。
#[derive(Debug, Clone)]
struct CatchupBudget {
    sent_events: usize,
    sent_bytes: usize,
    max_events: usize,
    max_bytes: usize,
}

impl Default for CatchupBudget {
    fn default() -> Self {
        Self::new(CATCHUP_MAX_EVENTS, CATCHUP_MAX_BYTES)
    }
}

impl CatchupBudget {
    fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            sent_events: 0,
            sent_bytes: 0,
            max_events,
            max_bytes,
        }
    }

    /// 尝试计入一条即将发送的补齐事件；若超条数或体积上限则返回 `false`（触发显式 `StreamResync`）。
    fn try_consume(&mut self, envelope: &EventEnvelope) -> bool {
        let next_events = self.sent_events.saturating_add(1);
        if next_events > self.max_events {
            return false;
        }
        let next_bytes = self.sent_bytes.saturating_add(serialized_len(envelope));
        if next_bytes > self.max_bytes {
            return false;
        }
        self.sent_events = next_events;
        self.sent_bytes = next_bytes;
        true
    }
}

#[derive(Default)]
pub(in crate::gateway) struct CatchupPage<'a> {
    // select! 被心跳等分支抢占后，从同一查询恢复；避免重复读页及遗留附件阻塞任务。
    loading: Option<BoxFuture<'a, Result<Vec<EventEnvelope>, StoreError>>>,
    rows: VecDeque<(EventEnvelope, Option<bool>)>,
    pending_resync: Option<u64>,
    budget: CatchupBudget,
    exhausted: bool,
    #[cfg(test)]
    reads: usize,
}

impl<'a> CatchupPage<'a> {
    /// 标记需要直接发送显式 `StreamResync`（例如客户端携带了超前于服务端的 `since_seq`）。
    pub(in crate::gateway) fn schedule_resync(&mut self, target_seq: u64) {
        self.rows.clear();
        self.loading = None;
        self.pending_resync = Some(target_seq);
        self.exhausted = true;
    }

    /// 是否仍有待下发的 `StreamResync` 帧。
    pub(in crate::gateway) fn has_pending_resync(&self) -> bool {
        self.pending_resync.is_some()
    }

    #[cfg(test)]
    async fn step(
        &mut self,
        writer: &OutboundWriter,
        state: &'a AppState,
        child_cache: &mut ChildSessionCache,
        cursor: u64,
    ) -> (u64, bool, bool) {
        self.step_to(writer, state, child_cache, None, cursor, None)
            .await
    }

    pub(in crate::gateway) async fn step_to(
        &mut self,
        writer: &OutboundWriter,
        state: &'a AppState,
        child_cache: &mut ChildSessionCache,
        conn_id: Option<uuid::Uuid>,
        mut cursor: u64,
        target_seq: Option<u64>,
    ) -> (u64, bool, bool) {
        if self.pending_resync.is_some() {
            return self.drain_resync(writer, cursor);
        }
        if self.rows.is_empty() {
            let query = self.loading.get_or_insert_with(|| {
                Box::pin(state.store.list_events_since(cursor, CATCHUP_CHUNK_LIMIT))
            });
            let result = query.await;
            self.loading = None;
            let batch = match result {
                Ok(batch) => batch,
                Err(err) => {
                    tracing::warn!("补齐事件失败，断开连接以待客户端续传: {err}");
                    return (cursor, false, true);
                }
            };
            #[cfg(test)]
            {
                self.reads += 1;
            }
            self.exhausted = batch.len() < CATCHUP_CHUNK_LIMIT as usize;
            self.rows.extend(batch.into_iter().map(|env| (env, None)));
        }
        for (env, skip) in &mut self.rows {
            if skip.is_none() {
                if conn_id.is_some_and(|id| {
                    is_stream_body_event(&env.event)
                        && state
                            .focus
                            .should_skip_body_stream(id, env.session_id.as_deref())
                }) {
                    *skip = Some(true);
                    continue;
                }
                match child_cache.should_skip_for_link(state, env).await {
                    Ok(val) => *skip = Some(val),
                    Err(err) => {
                        tracing::warn!(
                            seq = env.seq,
                            "补齐校验事件归属失败，断开连接以待客户端续传: {err}"
                        );
                        return (cursor, false, true);
                    }
                }
            }
        }
        while let Some((env, skip)) = self.rows.front() {
            if *skip != Some(true) && !self.budget.try_consume(env) {
                let target = match target_seq {
                    Some(t) => t.max(cursor),
                    None => match state.store.latest_seq().await {
                        Ok(latest) => latest.max(cursor),
                        Err(err) => {
                            tracing::warn!("查询最新序号失败，断开连接以待客户端续传: {err}");
                            return (cursor, false, true);
                        }
                    },
                };
                tracing::info!(
                    cursor,
                    target,
                    "断线补齐超出条数或体积上限，下发显式 StreamResync"
                );
                self.rows.clear();
                self.exhausted = true;
                self.pending_resync = Some(target);
                return self.drain_resync(writer, cursor);
            }
            let permit = if *skip == Some(true) {
                None
            } else {
                match writer.data_tx.try_reserve() {
                    Ok(permit) => Some(permit),
                    Err(TrySendError::Full(_)) => return (cursor, true, false),
                    Err(TrySendError::Closed(_)) => return (cursor, false, true),
                }
            };
            let Some((envelope, _)) = self.rows.pop_front() else {
                break;
            };
            cursor = envelope.seq;
            if let Some(permit) = permit {
                permit.send((ServerFrame::Event { envelope }, None));
            }
        }
        (cursor, true, self.exhausted)
    }

    fn drain_resync(&mut self, writer: &OutboundWriter, cursor: u64) -> (u64, bool, bool) {
        let Some(latest_seq) = self.pending_resync else {
            return (cursor, true, true);
        };
        let permit = match writer.data_tx.try_reserve() {
            Ok(permit) => permit,
            Err(TrySendError::Full(_)) => return (cursor, true, false),
            Err(TrySendError::Closed(_)) => return (cursor, false, true),
        };
        self.pending_resync = None;
        permit.send((ServerFrame::StreamResync { latest_seq }, None));
        (latest_seq.max(cursor), true, true)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mesh_protocol::{Event, HubScope};
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::gateway::tests::{
        TestChannel, connect, new_test_session, next_frame, pair_link, test_app_state,
    };

    type OutRx = mpsc::Receiver<(ServerFrame, Option<oneshot::Sender<bool>>)>;

    fn test_catchup_writer(cap: usize) -> (OutboundWriter, OutRx, tokio::task::JoinHandle<()>) {
        let (ch, _, _) = TestChannel::pair(None, None);
        let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
        let (tx, rx) = mpsc::channel(cap);
        writer.data_tx = tx;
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
            matches!(rx.try_recv()?, (ServerFrame::Event { envelope }, _) if envelope.seq == expected)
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
            let (frame, _) = rx.try_recv()?;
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
        while let Ok((frame, _)) = rx.try_recv() {
            match frame {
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
}
