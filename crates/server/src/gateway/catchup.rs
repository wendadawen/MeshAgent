//! 连接私有的补齐页。允许查询和归属检查被抢占，实际出队与推进游标之间没有 await。
use super::{AppState, CATCHUP_CHUNK_LIMIT, ChildSessionCache, OutboundWriter};
use crate::storage::StoreError;
use futures_util::future::BoxFuture;
use mesh_protocol::{EventEnvelope, ServerFrame};
use std::collections::VecDeque;
use tokio::sync::mpsc::error::TrySendError;

#[derive(Default)]
pub(in crate::gateway) struct CatchupPage<'a> {
    // select! 被心跳等分支抢占后，从同一查询恢复；避免重复读页及遗留附件阻塞任务。
    loading: Option<BoxFuture<'a, Result<Vec<EventEnvelope>, StoreError>>>,
    rows: VecDeque<(EventEnvelope, Option<bool>)>,
    exhausted: bool,
    #[cfg(test)]
    reads: usize,
}

impl<'a> CatchupPage<'a> {
    pub(in crate::gateway) async fn step(
        &mut self,
        writer: &OutboundWriter,
        state: &'a AppState,
        child_cache: &mut ChildSessionCache,
        mut cursor: u64,
    ) -> (u64, bool, bool) {
        if self.rows.is_empty() {
            let query = self
                .loading
                .get_or_insert_with(|| state.store.list_events_since(cursor, CATCHUP_CHUNK_LIMIT));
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
                *skip = Some(child_cache.should_skip_for_link(state, env).await);
            }
        }
        while let Some((_, skip)) = self.rows.front() {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::{TestChannel, test_app_state};
    use mesh_protocol::{Event, HubScope};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn interrupted_read_resumes_the_same_page() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = test_app_state().await?;
        let cursor = state.store.latest_seq().await?;
        let expected = cursor + 1;
        let (ch, _, _) = TestChannel::pair(None, None);
        let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
        let (tx, mut rx) = mpsc::channel(1);
        writer.data_tx = tx;
        let mut cache = ChildSessionCache::default();
        let (release, wait) = tokio::sync::oneshot::channel();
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
            std::time::Duration::from_secs(2),
            page.step(&writer, &state, &mut cache, cursor),
        )
        .await?;
        assert_eq!(result, (expected, true, true));
        assert!(
            matches!(rx.try_recv()?, (ServerFrame::Event { envelope }, _) if envelope.seq == expected)
        );
        assert!(page.loading.is_none());
        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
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
        let (ch, _, _) = TestChannel::pair(None, None);
        let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
        let (tx, mut rx) = mpsc::channel(1);
        writer.data_tx = tx;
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
            assert!(matches!(frame, ServerFrame::Event{envelope} if envelope.seq==*seq));
            cursor = next;
        }
        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(2), task).await??;
        Ok(())
    }
}
