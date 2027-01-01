//! 连接私有的补齐页与条数/体积预算。允许查询和归属检查被抢占，实际出队与推进游标之间没有 await。

use std::collections::VecDeque;

use futures_util::future::BoxFuture;
use mesh_protocol::{EventEnvelope, ServerFrame};
use tokio::sync::mpsc::error::TrySendError;

use super::{
    AppState, CATCHUP_CHUNK_LIMIT, ChildSessionCache, OutboundWriter, should_skip_for_conn,
};
use crate::storage::StoreError;

/// 单次断线补齐允许逐条回放的最大事件数，超出后发送显式 `StreamResync`。
const CATCHUP_MAX_EVENTS: usize = 256;
/// 单次断线补齐允许逐条回放的最大序列化字节数（1 MiB），防止弱网/中继通道被历史正文淹没。
const CATCHUP_MAX_BYTES: usize = 1024 * 1024;
/// 单次断线补齐允许扫描的总事件数上限（含被子会话/聚焦过滤跳过的行），防止海量跳过行引发数百次 SQLite 查页。
const CATCHUP_MAX_SCANNED: usize = 2048;

/// 单次补齐过程的条数、体积与扫描行数预算追踪器。
#[derive(Debug, Clone)]
struct CatchupBudget {
    sent_events: usize,
    sent_bytes: usize,
    scanned_events: usize,
    max_events: usize,
    max_bytes: usize,
    max_scanned: usize,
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
            scanned_events: 0,
            max_events,
            max_bytes,
            max_scanned: CATCHUP_MAX_SCANNED,
        }
    }

    #[cfg(test)]
    fn with_max_scanned(mut self, max_scanned: usize) -> Self {
        self.max_scanned = max_scanned;
        self
    }

    /// 计入一条扫描过的补齐事件（含跳过行）；超过扫描上限时返回 `false`（触发显式 `StreamResync`）。
    fn try_scan(&mut self) -> bool {
        let next = self.scanned_events.saturating_add(1);
        if next > self.max_scanned {
            return false;
        }
        self.scanned_events = next;
        true
    }

    /// 尝试计入一条即将发送的补齐事件；若超扫描、条数或体积上限则返回 `false`（触发显式 `StreamResync`）。
    fn try_consume_bytes(&mut self, est_bytes: usize) -> bool {
        let next_scanned = self.scanned_events.saturating_add(1);
        if next_scanned > self.max_scanned {
            return false;
        }
        let next_events = self.sent_events.saturating_add(1);
        if next_events > self.max_events {
            return false;
        }
        let next_bytes = self.sent_bytes.saturating_add(est_bytes);
        if next_bytes > self.max_bytes {
            return false;
        }
        self.scanned_events = next_scanned;
        self.sent_events = next_events;
        self.sent_bytes = next_bytes;
        true
    }

    #[cfg(test)]
    fn try_consume(&mut self, envelope: &EventEnvelope) -> bool {
        self.try_consume_bytes(crate::util::json_serialized_len(&ServerFrame::Event {
            envelope: envelope.clone(),
        }))
    }
}

#[derive(Default)]
pub(in crate::gateway) struct CatchupPage<'a> {
    // select! 被心跳等分支抢占后，从同一查询恢复；避免重复读页及遗留附件阻塞任务。
    loading: Option<BoxFuture<'a, Result<Vec<EventEnvelope>, StoreError>>>,
    images: Option<BoxFuture<'a, Result<Vec<EventEnvelope>, StoreError>>>,
    /// 仅缓存静态不可变的子会话正文过滤结论，绝不缓存动态可变的 `focus.should_skip_body_stream`。
    rows: VecDeque<(EventEnvelope, Option<bool>)>,
    pending_resync: Option<u64>,
    budget: CatchupBudget,
    exhausted: bool,
    /// 记录最近一条处理的事件是否被流过滤或子会话过滤跳过，避免 `target_seq` 末尾被吞后客户端补齐窗口永不收敛。
    skipped_tail: bool,
    #[cfg(test)]
    reads: usize,
}

impl<'a> CatchupPage<'a> {
    /// 标记需要直接发送显式 `StreamResync`（例如客户端携带了超前于服务端的 `since_seq`）。
    pub(in crate::gateway) fn schedule_resync(&mut self, target_seq: u64) {
        self.rows.clear();
        self.images = None;
        self.loading = None;
        self.pending_resync = Some(target_seq);
        self.exhausted = true;
        self.skipped_tail = false;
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
                Box::pin(
                    state
                        .store
                        .catchup_candidates(cursor, target_seq, CATCHUP_CHUNK_LIMIT),
                )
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
        for (env, skip_child) in &mut self.rows {
            if target_seq.is_some_and(|t| env.seq > t) {
                break;
            }
            if skip_child.is_none() {
                match child_cache.should_skip_for_link(state, env).await {
                    Ok(val) => *skip_child = Some(val),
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
        let initial = cursor;
        while let Some((env, skip_child)) = self.rows.front() {
            if target_seq.is_some_and(|t| env.seq > t) {
                self.rows.clear();
                self.exhausted = true;
                break;
            }
            let skip = should_skip_for_conn(state, conn_id, env, *skip_child == Some(true));
            if skip {
                self.images = None;
                if !self.budget.try_scan() {
                    return self.trigger_resync(writer, state, cursor, target_seq).await;
                }
                let Some((envelope, _)) = self.rows.pop_front() else {
                    break;
                };
                cursor = envelope.seq;
                self.skipped_tail = true;
                continue;
            }
            if state.store.needs_images(env) {
                // 交付过的游标先返回给主循环，避免在等待磁盘时被心跳抢占。
                if cursor != initial {
                    return (cursor, true, false);
                }
                let query = self.images.get_or_insert_with(|| {
                    let cap = (self.budget.max_events - self.budget.sent_events)
                        .min(self.budget.max_scanned - self.budget.scanned_events);
                    let batch = self
                        .rows
                        .iter()
                        .take(cap)
                        .take_while(|(e, child)| {
                            state.store.needs_images(e)
                                && !should_skip_for_conn(state, conn_id, e, *child == Some(true))
                        })
                        .map(|(e, _)| e.clone())
                        .collect();
                    Box::pin(
                        state
                            .store
                            .catchup_images(batch, self.budget.max_bytes - self.budget.sent_bytes),
                    )
                });
                let result = query.await;
                self.images = None;
                match result {
                    Ok(images) if images.is_empty() => {
                        return self.trigger_resync(writer, state, cursor, target_seq).await;
                    }
                    Ok(images) => {
                        for (row, hydrated) in self.rows.iter_mut().zip(images) {
                            row.0 = hydrated;
                        }
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(%err,"补齐图片读取失败");
                        return (cursor, false, true);
                    }
                }
            }
            let Some((mut envelope, child)) = self.rows.pop_front() else {
                break;
            };
            if let Some(id) = conn_id {
                state.focus.apply_suppress_notify(id, &mut envelope);
            }
            let seq = envelope.seq;
            let frame = ServerFrame::Event { envelope };
            let cost = crate::util::json_serialized_len(&frame);
            let mut budget = self.budget.clone();
            if !budget.try_consume_bytes(cost) {
                if let ServerFrame::Event { envelope } = frame {
                    self.rows.push_front((envelope, child));
                }
                return self.trigger_resync(writer, state, cursor, target_seq).await;
            }
            match writer.try_reserve_data(cost) {
                Ok(permit) => permit.send(frame),
                Err(TrySendError::Full(_)) => {
                    if let ServerFrame::Event { envelope } = frame {
                        self.rows.push_front((envelope, child));
                    }
                    return (cursor, true, false);
                }
                Err(TrySendError::Closed(_)) => return (cursor, false, true),
            }
            self.budget = budget;
            cursor = seq;
            self.skipped_tail = false;
        }
        // 补齐到达 target_seq 但末尾事件被过滤跳过时，补发 StreamResync 锚点确保客户端收敛补齐窗口。
        if let Some(target) = target_seq
            && (self.skipped_tail || cursor < target)
            && (self.exhausted || cursor >= target)
        {
            self.skipped_tail = false;
            self.exhausted = true;
            self.pending_resync = Some(target.max(cursor));
            return self.drain_resync(writer, cursor);
        }
        (cursor, true, self.exhausted)
    }

    async fn trigger_resync(
        &mut self,
        writer: &OutboundWriter,
        state: &AppState,
        cursor: u64,
        target_seq: Option<u64>,
    ) -> (u64, bool, bool) {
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
            "断线补齐超出扫描、条数或体积上限，下发显式 StreamResync"
        );
        self.rows.clear();
        self.exhausted = true;
        self.skipped_tail = false;
        self.pending_resync = Some(target);
        self.drain_resync(writer, cursor)
    }

    fn drain_resync(&mut self, writer: &OutboundWriter, cursor: u64) -> (u64, bool, bool) {
        let Some(latest_seq) = self.pending_resync else {
            return (cursor, true, true);
        };
        let permit = match writer.try_reserve_data(64) {
            Ok(permit) => permit,
            Err(TrySendError::Full(_)) => return (cursor, true, false),
            Err(TrySendError::Closed(_)) => return (cursor, false, true),
        };
        self.pending_resync = None;
        permit.send(ServerFrame::StreamResync { latest_seq });
        (latest_seq.max(cursor), true, true)
    }
}

#[cfg(test)]
#[path = "catchup_tests.rs"]
mod tests;

#[cfg(test)]
mod filter_tail_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mesh_protocol::{ApprovalRequest, Event, StreamFilter};
    use tokio::sync::mpsc;

    use super::*;
    use crate::gateway::tests::{TestChannel, new_test_session, test_app_state};

    #[tokio::test]
    async fn filtered_tail_at_target_seq_emits_stream_resync_anchor()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = test_app_state().await?;
        let s1 = new_test_session(&state).await;
        let s2 = new_test_session(&state).await;
        let cursor = state.store.latest_seq().await?;
        let ap_seq = state
            .store
            .append_event(
                Some(&s2.id),
                Event::ApprovalRequested {
                    request: ApprovalRequest {
                        id: "ap-tail".into(),
                        session_id: s2.id.clone(),
                        tool_name: "Bash".into(),
                        summary: "echo hi".into(),
                        detail: None,
                        created_at: 1,
                    },
                },
            )
            .await?
            .seq;
        let tail_seq = state
            .store
            .append_event(
                Some(&s2.id),
                Event::TextDelta {
                    text: "filtered-tail".into(),
                },
            )
            .await?
            .seq;

        let conn_id = uuid::Uuid::new_v4();
        state.focus.set(
            conn_id,
            Some(s1.id.clone()),
            true,
            false,
            StreamFilter::Session {
                session_id: s1.id.clone(),
            },
        );

        let (ch, _, _) = TestChannel::pair(None, None);
        let (mut writer, task) = OutboundWriter::spawn(Arc::from(ch));
        let (tx, mut rx) = mpsc::channel(1);
        writer.replace_data_tx_for_test(tx);
        let mut cache = ChildSessionCache::default();
        let mut page = CatchupPage::default();

        // 第 1 步先发出审批事件填满 cap=1，再跳过被 StreamFilter 过滤的 tail_seq，
        // 触发尾部锚点挂起并在槽位释放后补发 StreamResync(tail_seq)。
        let (c1, alive1, done1) = page
            .step_to(
                &writer,
                &state,
                &mut cache,
                Some(conn_id),
                cursor,
                Some(tail_seq),
            )
            .await;
        assert_eq!((c1, alive1, done1), (tail_seq, true, false));
        assert!(page.has_pending_resync());
        assert!(matches!(
            rx.try_recv()?.frame,
            ServerFrame::Event { envelope } if envelope.seq == ap_seq
        ));

        let (c2, alive2, done2) = page
            .step_to(
                &writer,
                &state,
                &mut cache,
                Some(conn_id),
                c1,
                Some(tail_seq),
            )
            .await;
        assert_eq!((c2, alive2, done2), (tail_seq, true, true));
        assert!(!page.has_pending_resync());
        assert_eq!(
            rx.try_recv()?.frame,
            ServerFrame::StreamResync {
                latest_seq: tail_seq
            }
        );

        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), task).await??;
        Ok(())
    }
}
