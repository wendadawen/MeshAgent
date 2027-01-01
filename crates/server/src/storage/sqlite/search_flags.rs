//! 全文搜索后台索引工作器的脏状态、暂停/停止标志与进程内元数据重扫收敛逻辑。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::SqlitePool;

use super::codec::query_err;
use super::search::{
    clear_backfill_markers_tx, format_session_meta, mark_backfill_done_tx,
    prune_non_top_level_docs_tx, upsert_doc_tx,
};
use super::search_backfill::BackfillState;
use crate::storage::StoreError;

#[derive(Default)]
struct DirtyState {
    needs_backfill_reset: bool,
    needs_inprocess_rescan: bool,
    events_dropped: bool,
    reset_epoch: u64,
    rescan_epoch: u64,
    events_epoch: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RescanSnapshot {
    pub(super) rescan_epoch: u64,
    pub(super) events_epoch: Option<u64>,
    pub(super) reset_epoch: Option<u64>,
}

pub(super) struct WorkerFlags {
    pub(super) stop_backfill: AtomicBool,
    pub(super) paused_for_compact: AtomicBool,
    dirty: StdMutex<DirtyState>,
}

impl WorkerFlags {
    pub(super) fn new(stopped: bool) -> Self {
        Self {
            stop_backfill: AtomicBool::new(stopped),
            paused_for_compact: AtomicBool::new(false),
            dirty: StdMutex::new(DirtyState::default()),
        }
    }

    pub(super) fn mark_reset_needed(&self) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_backfill_reset = true;
    }

    pub(super) fn mark_meta_dirty(&self) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
    }

    /// 标记事件索引丢失或失败；返回是否为首次从未置位变为置位（用于限流告警）。
    pub(super) fn mark_events_dirty(&self) -> bool {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        let first_reset = !s.needs_backfill_reset;
        s.events_epoch = s.events_epoch.wrapping_add(1);
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.events_dropped = true;
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
        first_reset
    }

    pub(super) fn mark_queue_dropped(&self, is_event: bool) -> bool {
        if is_event {
            return self.mark_events_dirty();
        }
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        let first_reset = !s.needs_backfill_reset;
        s.rescan_epoch = s.rescan_epoch.wrapping_add(1);
        s.reset_epoch = s.reset_epoch.wrapping_add(1);
        s.needs_inprocess_rescan = true;
        s.needs_backfill_reset = true;
        first_reset
    }

    pub(super) fn needs_backfill_reset(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).needs_backfill_reset
    }

    pub(super) fn needs_inprocess_rescan(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).needs_inprocess_rescan
    }

    pub(super) fn events_dropped(&self) -> bool {
        crate::util::lock_unpoisoned(&self.dirty).events_dropped
    }

    pub(super) fn has_any_dirty(&self) -> bool {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_backfill_reset || s.needs_inprocess_rescan || s.events_dropped
    }

    pub(super) fn snapshot_reset(&self) -> Option<u64> {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_backfill_reset.then_some(s.reset_epoch)
    }

    pub(super) fn clear_reset_if(&self, epoch: u64) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if s.reset_epoch == epoch {
            s.needs_backfill_reset = false;
        }
    }

    pub(super) fn snapshot_rescan(&self) -> Option<RescanSnapshot> {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        s.needs_inprocess_rescan.then_some(RescanSnapshot {
            rescan_epoch: s.rescan_epoch,
            events_epoch: s.events_dropped.then_some(s.events_epoch),
            reset_epoch: s.needs_backfill_reset.then_some(s.reset_epoch),
        })
    }

    pub(super) fn clear_rescan_meta_if(&self, snap: RescanSnapshot) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if !s.events_dropped && s.rescan_epoch == snap.rescan_epoch {
            s.needs_inprocess_rescan = false;
        }
    }

    pub(super) fn rescan_snapshot_matches(&self, snap: RescanSnapshot) -> bool {
        let s = crate::util::lock_unpoisoned(&self.dirty);
        let events_ok = match snap.events_epoch {
            Some(ep) => s.events_epoch == ep,
            None => !s.events_dropped,
        };
        let reset_ok = match snap.reset_epoch {
            Some(ep) => s.reset_epoch == ep,
            None => !s.needs_backfill_reset,
        };
        events_ok && reset_ok && s.rescan_epoch == snap.rescan_epoch
    }

    pub(super) fn clear_after_rescan_done(&self, snap: RescanSnapshot) {
        let mut s = crate::util::lock_unpoisoned(&self.dirty);
        if let Some(ep) = snap.events_epoch
            && s.events_epoch == ep
        {
            s.events_dropped = false;
        }
        if !s.events_dropped && s.rescan_epoch == snap.rescan_epoch {
            s.needs_inprocess_rescan = false;
        }
        if let Some(ep) = snap.reset_epoch
            && s.reset_epoch == ep
        {
            s.needs_backfill_reset = false;
        }
    }
}

/// 进程内元数据重扫的三态结论，防止调用方把空库收敛误当成普通 `None` 而用过期 `outer` 反转落盘标记。
pub(super) enum RescanOutcome {
    Started(Box<BackfillState>),
    EmptyConverged,
    MetaDoneOrRetry,
}

pub(super) async fn run_inprocess_rescan_outcome(
    pool: &SqlitePool,
    flags: &WorkerFlags,
) -> RescanOutcome {
    run_inprocess_rescan_outcome_with_hook(pool, flags, || {}).await
}

pub(super) async fn run_inprocess_rescan_outcome_with_hook(
    pool: &SqlitePool,
    flags: &WorkerFlags,
    after_meta_upsert: impl FnOnce(),
) -> RescanOutcome {
    if flags.paused_for_compact.load(Ordering::Acquire) {
        return RescanOutcome::MetaDoneOrRetry;
    }
    let Some(snap) = flags.snapshot_rescan() else {
        return RescanOutcome::MetaDoneOrRetry;
    };
    let sessions: Vec<(String, String, String)> =
        match sqlx::query_as("SELECT id, title, cwd FROM sessions WHERE parent_id IS NULL")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!("进程内补建搜索元数据查询失败，保留重试标记: {err}");
                return RescanOutcome::MetaDoneOrRetry;
            }
        };
    if sessions.is_empty() {
        if flags.paused_for_compact.load(Ordering::Acquire) {
            return RescanOutcome::MetaDoneOrRetry;
        }
        return clear_empty_rescan(pool, flags, snap).await;
    }
    if let Err(err) = upsert_meta_batch(pool, &sessions).await {
        tracing::warn!("进程内补建搜索元数据写入失败，保留重试标记: {err}");
        return RescanOutcome::MetaDoneOrRetry;
    }
    after_meta_upsert();
    if flags.events_dropped() {
        let top_ids = sessions.into_iter().map(|(id, _, _)| id).collect();
        return RescanOutcome::Started(Box::new(BackfillState {
            top_ids,
            dirty_after_resume: HashSet::new(),
            cursor: -1,
            buffers: HashMap::new(),
            waiters: Vec::new(),
            dropped_during_backfill: false,
            rescan_snapshot: Some(snap),
            done: false,
        }));
    }
    flags.clear_rescan_meta_if(snap);
    RescanOutcome::MetaDoneOrRetry
}

async fn clear_empty_rescan(
    pool: &SqlitePool,
    flags: &WorkerFlags,
    snap: RescanSnapshot,
) -> RescanOutcome {
    let res: Result<bool, StoreError> = async {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        // 两项判空均置于写事务内消除 TOCTOU：并发插入了顶层会话则回滚并保留重试标记。
        let has_top: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE parent_id IS NULL)")
                .fetch_one(&mut *tx)
                .await
                .map_err(query_err)?;
        if has_top {
            tx.rollback().await.map_err(query_err)?;
            return Ok(false);
        }
        prune_non_top_level_docs_tx(&mut tx).await?;
        let has_events: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events)")
            .fetch_one(&mut *tx)
            .await
            .map_err(query_err)?;
        if has_events {
            clear_backfill_markers_tx(&mut tx).await?;
        } else {
            mark_backfill_done_tx(&mut tx).await?;
        }
        tx.commit().await.map_err(query_err)?;
        Ok(true)
    }
    .await;
    match res {
        Ok(true) => {
            flags.clear_after_rescan_done(snap);
            RescanOutcome::EmptyConverged
        }
        Ok(false) => RescanOutcome::MetaDoneOrRetry,
        Err(err) => {
            tracing::warn!("无顶层会话收敛搜索回填标记失败，保留重试标记: {err}");
            RescanOutcome::MetaDoneOrRetry
        }
    }
}

pub(super) async fn upsert_meta_batch(
    pool: &SqlitePool,
    sessions: &[(String, String, String)],
) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    prune_non_top_level_docs_tx(&mut tx).await?;
    for (id, title, cwd) in sessions {
        upsert_doc_tx(&mut tx, id, "meta", &format_session_meta(title, cwd)).await?;
    }
    tx.commit().await.map_err(query_err)
}
