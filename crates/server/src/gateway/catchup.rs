//! 连接私有的补齐页。允许查询和归属检查被抢占，实际出队与推进游标之间没有 await。
use super::{
    AppState, CATCHUP_CHUNK_LIMIT, CatchupBudget, ChildSessionCache, OutboundWriter,
    build_resync_events,
};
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
    resync_pending: VecDeque<EventEnvelope>,
    resync_target: Option<u64>,
    force_resync: bool,
    budget: CatchupBudget,
    exhausted: bool,
    #[cfg(test)]
    reads: usize,
    #[cfg(test)]
    fell_back: bool,
}

impl<'a> CatchupPage<'a> {
    /// 标记需要直接退回轻量快照重同步（例如客户端携带了超前于服务端的 `since_seq`）。
    pub(in crate::gateway) fn schedule_resync(&mut self, target_seq: u64) {
        self.rows.clear();
        self.loading = None;
        self.force_resync = true;
        self.resync_target = Some(target_seq);
        self.exhausted = true;
    }

    /// 是否仍有未完成的快照重同步帧待下发。
    pub(in crate::gateway) fn has_pending_resync(&self) -> bool {
        self.force_resync || !self.resync_pending.is_empty()
    }

    #[cfg(test)]
    pub(in crate::gateway) fn with_budget(budget: CatchupBudget) -> Self {
        Self {
            budget,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(in crate::gateway) async fn step(
        &mut self,
        writer: &OutboundWriter,
        state: &'a AppState,
        child_cache: &mut ChildSessionCache,
        cursor: u64,
    ) -> (u64, bool, bool) {
        self.step_to(writer, state, child_cache, cursor, None).await
    }

    pub(in crate::gateway) async fn step_to(
        &mut self,
        writer: &OutboundWriter,
        state: &'a AppState,
        child_cache: &mut ChildSessionCache,
        mut cursor: u64,
        target_seq: Option<u64>,
    ) -> (u64, bool, bool) {
        if self.force_resync {
            let target = self
                .resync_target
                .or(target_seq)
                .unwrap_or(cursor)
                .max(cursor);
            self.force_resync = false;
            self.resync_target = Some(target);
            self.resync_pending = build_resync_events(state, target).await.into();
            #[cfg(test)]
            {
                self.fell_back = true;
            }
        }
        if !self.resync_pending.is_empty() {
            return self.drain_resync(writer, cursor);
        }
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
        while let Some((env, skip)) = self.rows.front() {
            if *skip != Some(true) && !self.budget.try_consume(env) {
                let target = match target_seq {
                    Some(t) => t.max(cursor),
                    None => state.store.latest_seq().await.unwrap_or(cursor).max(cursor),
                };
                tracing::info!(
                    cursor,
                    target,
                    "断线补齐超出条数或体积上限，优雅退回快照重同步"
                );
                self.rows.clear();
                self.exhausted = true;
                self.resync_target = Some(target);
                self.resync_pending = build_resync_events(state, target).await.into();
                #[cfg(test)]
                {
                    self.fell_back = true;
                }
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
        while !self.resync_pending.is_empty() {
            let permit = match writer.data_tx.try_reserve() {
                Ok(permit) => permit,
                Err(TrySendError::Full(_)) => return (cursor, true, false),
                Err(TrySendError::Closed(_)) => return (cursor, false, true),
            };
            if let Some(envelope) = self.resync_pending.pop_front() {
                permit.send((ServerFrame::Event { envelope }, None));
            }
        }
        let next = self.resync_target.take().unwrap_or(cursor).max(cursor);
        (next, true, true)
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
