//! 单会话历史分页与统计快照：以实际页尾作为一致性水位；未提交的缓存草稿不对外可见。
use super::{
    DEFAULT_HISTORY_PAGE_LIMIT, HISTORY_PAGE_BYTES, MAX_HISTORY_PAGE_LIMIT, SessionManager,
};
use crate::sessions::{SessionError, engine, telemetry};
use crate::storage::SqliteStore;
use mesh_protocol::{Event, EventEnvelope, SessionStats};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_STATS: usize = 256;
type StatsSlot = Arc<Mutex<SessionStats>>;
#[derive(Default)]
pub(super) struct StatsCache {
    slots: Mutex<VecDeque<(String, StatsSlot)>>,
    #[cfg(test)]
    pub(super) gap_reads: std::sync::atomic::AtomicUsize,
}

impl StatsCache {
    async fn slot(&self, id: &str) -> StatsSlot {
        let mut cache = self.slots.lock().await;
        let entry = cache
            .iter()
            .position(|(key, _)| key == id)
            .and_then(|i| cache.remove(i))
            .unwrap_or_else(|| (id.into(), Arc::default()));
        let slot = Arc::clone(&entry.1);
        cache.push_back(entry);
        if cache.len() > MAX_STATS {
            cache.pop_front();
        }
        slot
    }

    async fn snapshot(
        &self,
        store: &SqliteStore,
        id: &str,
        events: &[EventEnvelope],
        has_more: bool,
    ) -> Result<SessionStats, SessionError> {
        let tail = events.last().map_or(0, |e| e.seq);
        let slot = self.slot(id).await;
        let mut current = slot.lock().await;
        if current.as_of_seq == tail && current.context_peak.is_some() {
            return Ok(current.clone());
        }
        // 并发读旧页不能拿较新的统计配旧正文，也不能让共享水位回退。
        let mut next = if current.as_of_seq <= tail {
            current.clone()
        } else {
            SessionStats::default()
        };
        let before_page = events.first().map_or(0, |e| e.seq.saturating_sub(1));
        if has_more && next.as_of_seq < before_page {
            #[cfg(test)]
            self.gap_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            store
                .scan_session_telemetry_events(id, next.as_of_seq, before_page, &mut |env| {
                    telemetry::extend_session_stats(&mut next, std::slice::from_ref(&env));
                })
                .await
                .map_err(engine::map_store)?;
        }
        // 新页通常已经覆盖了命中缓存后的所有增量，无需第二次读库。
        telemetry::extend_session_stats(&mut next, events);
        if tail >= current.as_of_seq {
            *current = next.clone();
        }
        Ok(next)
    }
}

impl SessionManager {
    pub(super) async fn validate_retry(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<(), SessionError> {
        let previous = self
            .engine
            .store
            .summary_events_desc(
                session_id,
                None,
                None,
                &["turn_finished", "agent_switched"],
                1,
            )
            .await
            .map_err(engine::map_store)?
            .pop();
        if !matches!(previous.map(|e|e.event),Some(Event::TurnFinished{turn_id,ok:false,interrupted:false,..}) if turn_id==id)
        {
            return Err(SessionError::InvalidInput("重试的轮次已变化".into()));
        }
        Ok(())
    }
    /// 队列与历史共用页尾水位，避免撤回事件已入库但内存尚未提交时读到旧队列。
    pub(super) async fn queue_at(
        &self,
        id: &str,
        events: &[EventEnvelope],
        tail: u64,
    ) -> Result<(Vec<mesh_protocol::QueuedMessage>, bool), SessionError> {
        for env in events.iter().rev() {
            if let Event::QueueUpdated { queue, held } = &env.event {
                return Ok((queue.clone(), *held));
            }
        }
        if tail > 0
            && let Some(EventEnvelope {
                event: Event::QueueUpdated { queue, held },
                ..
            }) = self
                .engine
                .store
                .list_session_events_range_by_types_desc(
                    id,
                    None,
                    Some(tail),
                    &["queue_updated"],
                    1,
                )
                .await
                .map_err(engine::map_store)?
                .pop()
        {
            return Ok((queue, held));
        }
        Ok((Vec::new(), false))
    }

    pub async fn get_session_history(
        &self,
        session_id: &str,
        before: u64,
        limit: Option<u32>,
    ) -> Result<(Vec<EventEnvelope>, bool), SessionError> {
        let live = self.lives.lock().await.contains_key(session_id);
        if !live
            && !self
                .engine
                .store
                .session_exists(session_id)
                .await
                .map_err(engine::map_store)?
        {
            return Err(SessionError::NotFound(session_id.to_owned()));
        }
        let (events, has_more, _) = self.history_page(session_id, Some(before), limit).await?;
        Ok((events, has_more))
    }

    pub(super) async fn history_page(
        &self,
        id: &str,
        before_seq: Option<u64>,
        limit: Option<u32>,
    ) -> Result<(Vec<EventEnvelope>, bool, Option<SessionStats>), SessionError> {
        let before_seq = before_seq.map(|seq| seq.min(i64::MAX as u64));
        let page_limit = limit
            .unwrap_or(DEFAULT_HISTORY_PAGE_LIMIT)
            .clamp(1, MAX_HISTORY_PAGE_LIMIT);
        let mut raw = self
            .engine
            .store
            .history_candidates(id, before_seq, page_limit + 1)
            .await
            .map_err(engine::map_store)?;
        let mut has_more = raw.len() > page_limit as usize;
        if has_more {
            raw.remove(0);
            // 若 300 条页内完全落在单条超长回合中间（无任何边界），受控向前补查至首个边界（上限 2000 条），避免翻页腰斩。
            while has_more
                && raw.len() < MAX_HISTORY_PAGE_LIMIT as usize
                && !raw.iter().any(|env| is_page_boundary(&env.event))
                && let Some(oldest_seq) = raw.first().map(|e| e.seq)
            {
                // 物理读至少 64 条，按原逻辑页大小选取包含最近边界的那一组，避免 limit=1 逐条查库。
                let step = (MAX_HISTORY_PAGE_LIMIT - raw.len() as u32)
                    .min(page_limit * 64_u32.div_ceil(page_limit));
                let mut older = self
                    .engine
                    .store
                    .history_candidates(id, Some(oldest_seq), step.saturating_add(1))
                    .await
                    .map_err(engine::map_store)?;
                has_more = older.len() > step as usize;
                if has_more {
                    older.remove(0);
                }
                if older.is_empty() {
                    has_more = false;
                    break;
                }
                if step > page_limit
                    && let Some(distance) = older
                        .iter()
                        .rev()
                        .position(|env| is_page_boundary(&env.event))
                {
                    let keep = (distance as u32 + 1).next_multiple_of(page_limit) as usize;
                    if keep < older.len() {
                        older.drain(..older.len() - keep);
                        has_more = true;
                    }
                }
                older.append(&mut raw);
                raw = older;
            }
            if has_more {
                align_page_to_boundary(&mut raw);
            }
        }
        let stats = if before_seq.is_none() {
            Some(
                self.stats
                    .snapshot(self.engine.store.as_ref(), id, &raw, has_more)
                    .await?,
            )
        } else {
            None
        };
        let first_raw_seq = raw.first().map(|e| e.seq);
        let tail_raw_seq = raw.last().map(|e| e.seq);
        let last_boundary_seq = raw
            .iter()
            .rev()
            .find(|env| is_page_boundary(&env.event))
            .map(|e| e.seq);
        let (mut events, mut trimmed) = self
            .engine
            .store
            .finish_history_page(raw, HISTORY_PAGE_BYTES)
            .await
            .map_err(engine::map_store)?;
        // 若首页最新回合的 UserMessage 因包含大图被 2 MiB 预算裁掉（只剩 TurnStarted..TurnFinished），
        // 放宽单回合预算至 16 MiB（仍远低于 32 MiB 帧上限）以完整保留最新提问与图片。
        if trimmed
            && let Some(bseq) = last_boundary_seq
            && let Some(tail_seq) = tail_raw_seq
            && !events.iter().any(|env| is_page_boundary(&env.event))
            && events.first().is_some_and(|e| e.seq > bseq)
        {
            const MAX_SINGLE_TURN_HISTORY_BYTES: usize = 16 * 1024 * 1024;
            let turn_raw = self
                .engine
                .store
                .list_session_events_range(id, Some(bseq), Some(tail_seq), MAX_HISTORY_PAGE_LIMIT)
                .await
                .map_err(engine::map_store)?;
            let (turn_events, turn_trimmed) = self
                .engine
                .store
                .finish_history_page(turn_raw, MAX_SINGLE_TURN_HISTORY_BYTES)
                .await
                .map_err(engine::map_store)?;
            if turn_events.first().is_some_and(|e| e.seq == bseq) {
                events = turn_events;
                trimmed = turn_trimmed || first_raw_seq.is_some_and(|first| bseq > first);
            }
        }
        // 若字节裁剪切在旧回合中间，对齐到最近完整回合边界；若最新单回合已超预算则保留已裁剪尾部。
        if trimmed && events.len() > 1 {
            align_page_to_boundary(&mut events);
        }
        Ok((events, has_more || trimmed, stats))
    }
}

/// 若分页左端正好切在某回合中间，向后对齐到首个完整消息/回合边界，避免出现半截回合。
/// 被裁掉的前置碎事件仍小于 `events[0].seq`，会在下一次向前翻页时随所属回合完整拉回。
pub(super) fn align_page_to_boundary(events: &mut Vec<EventEnvelope>) {
    if events
        .first()
        .is_none_or(|env| is_page_boundary(&env.event))
    {
        return;
    }
    if let Some(cut) = events
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(idx, env)| is_page_boundary(&env.event).then_some(idx))
    {
        events.drain(..cut);
    }
}

fn is_page_boundary(event: &Event) -> bool {
    matches!(
        event,
        Event::UserMessage { .. } | Event::AgentSwitched { .. }
    )
}
