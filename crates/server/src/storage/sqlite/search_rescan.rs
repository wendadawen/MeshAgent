//! 全文搜索进程内元数据补建与空库收敛逻辑（从 `search_backfill.rs` 拆分以控制单文件体量）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use sqlx::SqlitePool;

use super::codec::query_err;
use super::search::{
    clear_backfill_markers_tx, format_session_meta, mark_backfill_done_tx, upsert_doc_tx,
};
use super::search_backfill::BackfillState;
use super::search_flags::{RescanSnapshot, WorkerFlags};
use crate::storage::StoreError;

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
    for (id, title, cwd) in sessions {
        upsert_doc_tx(&mut tx, id, "meta", &format_session_meta(title, cwd)).await?;
    }
    tx.commit().await.map_err(query_err)
}
