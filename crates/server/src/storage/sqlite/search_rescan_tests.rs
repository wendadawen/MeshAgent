//! 全文搜索边界回归单测：防重扫死循环、拉丁变音归一化、待处理队列满与库错重试及压缩让出。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use mesh_protocol::Event;

use super::SqliteStore;
use super::codec::query_err;
use super::search::BACKFILL_DONE_KEY;
use super::search_backfill::{handle_job, init_backfill, step_backfill_chunk};
use super::search_flags::{RescanOutcome, WorkerFlags, run_inprocess_rescan_outcome_with_hook};
use super::search_tokens::{fold_latin_diacritic, normalize_for_match};
use super::search_worker::{SearchJob, run_worker};
use super::test_support::sample_session;
use crate::storage::StoreError;

#[tokio::test]
async fn fts_mark_events_dirty_completes_without_infinite_rescan_loop() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-loop", "LOOP_CHECK", "/tmp", 1, false))
        .await?;
    let ev = Event::UserMessage {
        text: "RESCAN_TERMINATES_CLEANLY".into(),
        images: vec![],
        send_key: None,
    };
    store.append_event(Some("s-loop"), ev).await?;
    store.flush_search().await;
    store.search.mark_events_dirty();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        store.wait_search_backfill(),
    )
    .await
    .map_err(|_| StoreError::Query("FTS rescan 陷入死循环超时".into()))?;
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );
    assert_eq!(
        store
            .search_sessions("RESCAN_TERMINATES_CLEANLY", false, Some(5))
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn fts_normalizes_turkish_and_extended_latin_and_flush_yields_on_compact_pause()
-> Result<(), StoreError> {
    assert_eq!(normalize_for_match("İSTANBUL"), "istanbul");
    assert_eq!(
        normalize_for_match("čćšžřěůąęśźżăőűếộươ"),
        "ccszreuaeszzaoueouo"
    );

    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-p", "PAUSE_TEST", "/tmp", 1, false))
        .await?;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let mut state_opt = Some(init_backfill(&store.pool).await?.expect("state"));
    let flags = WorkerFlags::new(false);
    flags.mark_events_dirty();
    if let Some(state) = state_opt.as_mut() {
        state.rescan_snapshot = flags.snapshot_rescan();
    }
    flags.paused_for_compact.store(true, Ordering::Release);
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    let (cache, mut pending, mut deferred) =
        (Mutex::new(HashMap::new()), HashSet::new(), Vec::new());
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack_tx),
        &mut state_opt,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut pending,
        &flags,
    )
    .await;
    let state = state_opt.as_ref().expect("state retained");
    assert_eq!(state.cursor, -1, "暂停期间 Flush 必须立即退出不推进分片");
    assert!(!state.done && ack_rx.is_empty());
    Ok(())
}

#[tokio::test]
async fn fts_marks_events_dirty_on_full_pending_sessions_and_scope_db_error()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store.shutdown_search().await;
    let cache = Mutex::new(HashMap::new());
    let mut full_pending: HashSet<String> = (0..512).map(|i| format!("p-{i}")).collect();
    let f_full = WorkerFlags::new(false);
    let mut none_state = None;
    let mut deferred = Vec::new();
    let full_job = SearchJob::UserMessage("new-miss".into(), 1, "hi".into());
    handle_job(
        &store.pool,
        full_job,
        &mut none_state,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut full_pending,
        &f_full,
    )
    .await;
    assert!(
        f_full.events_dropped() && f_full.needs_inprocess_rescan() && f_full.needs_backfill_reset()
    );

    sqlx::query("DROP TABLE sessions")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let (f_err, mut empty_p) = (WorkerFlags::new(false), HashSet::new());
    let err_job = SearchJob::UserMessage("s-err".into(), 1, "hi".into());
    handle_job(
        &store.pool,
        err_job,
        &mut none_state,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut empty_p,
        &f_err,
    )
    .await;
    assert!(
        f_err.events_dropped() && f_err.needs_inprocess_rescan() && f_err.needs_backfill_reset()
    );
    Ok(())
}

#[tokio::test]
async fn fts_flush_else_branch_retains_rescan_state_and_merges_waiters() -> Result<(), StoreError> {
    use tokio::sync::oneshot::error::TryRecvError;

    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-el", "ELSE_WAIT", "/tmp", 1, false))
        .await?;
    let ev = Event::UserMessage {
        text: "ELSE_WAIT_BODY".into(),
        images: vec![],
        send_key: None,
    };
    store.append_event(Some("s-el"), ev).await?;
    store.flush_search().await;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "CREATE TRIGGER fail_fts_done BEFORE INSERT ON meta \
         WHEN NEW.key = 'fts_backfill_v2_done' \
         BEGIN SELECT RAISE(ABORT, 'injected busy'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    let (cache, mut pending, mut deferred) =
        (Mutex::new(HashMap::new()), HashSet::new(), Vec::new());
    let flags = WorkerFlags::new(false);
    let mut state_opt = None;

    // 首次 Flush(true) 走 else 分支启动 rescan，写入完成标记失败时必须回写状态且不提前发 ack1。
    flags.mark_events_dirty();
    let (ack1_tx, mut ack1_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack1_tx),
        &mut state_opt,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut pending,
        &flags,
    )
    .await;
    assert!(
        state_opt
            .as_ref()
            .is_some_and(|s| !s.done && s.waiters.len() == 1)
    );
    assert!(matches!(ack1_rx.try_recv(), Err(TryRecvError::Empty)));

    // 再次标脏触发 outer_dirty 重启：必须合并已有 waiters 并保持 done = false。
    flags.mark_events_dirty();
    let (ack2_tx, mut ack2_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack2_tx),
        &mut state_opt,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut pending,
        &flags,
    )
    .await;
    assert!(
        state_opt
            .as_ref()
            .is_some_and(|s| !s.done && s.waiters.len() == 2)
    );
    assert!(matches!(ack1_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(ack2_rx.try_recv(), Err(TryRecvError::Empty)));

    // 解除故障后再次 Flush(true)：补建完成且全部 waiters 收到响应。
    sqlx::query("DROP TRIGGER fail_fts_done")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let (ack3_tx, mut ack3_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack3_tx),
        &mut state_opt,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut pending,
        &flags,
    )
    .await;
    let mut state = state_opt.expect("state retained until worker wakes waiters");
    assert!(state.done);
    state.wake_waiters();
    assert_eq!(ack1_rx.try_recv(), Ok(()));
    assert_eq!(ack2_rx.try_recv(), Ok(()));
    assert_eq!(ack3_rx.try_recv(), Ok(()));
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );
    Ok(())
}

#[tokio::test]
async fn fts_fold_latin_diacritic_matches_sqlite_fts5_across_u00c0_to_u1eff()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    sqlx::query(
        "CREATE VIRTUAL TABLE t_fold USING fts5(\
         body, tokenize='unicode61 remove_diacritics 2 tokenchars ''・''')",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for cp in 0x00C0u32..=0x1EFF {
        let Some(ch) = char::from_u32(cp) else {
            continue;
        };
        if !ch.is_alphabetic() {
            continue;
        }
        let mut lower = ch.to_lowercase();
        let (Some(lc), None) = (lower.next(), lower.next()) else {
            continue;
        };
        if lc.is_ascii() || matches!(lc, 'ß' | 'ẞ' | 'İ') {
            continue;
        }
        if seen.insert(lc) {
            unique.push(lc);
        }
    }

    let mut tx = store.pool.begin().await.map_err(query_err)?;
    for &lc in &unique {
        sqlx::query("INSERT INTO t_fold(rowid, body) VALUES (?, ?)")
            .bind(lc as i64)
            .bind(lc.to_string())
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
    }
    tx.commit().await.map_err(query_err)?;

    let mut fts_folded: HashMap<char, char> = HashMap::new();
    for ascii in 'a'..='z' {
        let rows: Vec<(i64,)> = sqlx::query_as("SELECT rowid FROM t_fold WHERE t_fold MATCH ?")
            .bind(ascii.to_string())
            .fetch_all(&store.pool)
            .await
            .map_err(query_err)?;
        for (rowid,) in rows {
            let Some(lc) = char::from_u32(rowid as u32) else {
                continue;
            };
            let prev = fts_folded.insert(lc, ascii);
            assert_eq!(
                prev, None,
                "FTS5 码点 {lc} ({rowid:#x}) 命中多个 ASCII 字母"
            );
        }
    }

    let mut mismatches = Vec::new();
    for &lc in &unique {
        let expected = fts_folded.get(&lc).copied().unwrap_or(lc);
        let actual = fold_latin_diacritic(lc);
        if actual != expected {
            mismatches.push(format!(
                "U+{:04X} ({lc}): actual={actual} expected={expected}",
                lc as u32
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "fold_latin_diacritic 与 SQLite FTS5 不一致 ({} 处): {}",
        mismatches.len(),
        mismatches.join(", ")
    );
    Ok(())
}

#[tokio::test]
async fn fts_rescan_keeps_initial_snapshot_and_meta_dirty_skips_dropped_flag()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-snap", "SNAP_CHECK", "/tmp", 1, false))
        .await?;
    store.flush_search().await;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;

    // 1. upsert_meta_batch 期间并发标脏必须导致 rescan_snapshot_matches 为 false 且不得写 done。
    let flags = WorkerFlags::new(false);
    flags.mark_events_dirty();
    let RescanOutcome::Started(mut state) =
        run_inprocess_rescan_outcome_with_hook(&store.pool, &flags, || {
            flags.mark_meta_dirty();
        })
        .await
    else {
        panic!("expected rescan state");
    };
    let snap = state.rescan_snapshot.expect("rescan snapshot");
    assert!(!flags.rescan_snapshot_matches(snap));
    assert!(step_backfill_chunk(&store.pool, &mut state, &flags).await?);
    assert!(store.get_meta(BACKFILL_DONE_KEY).await?.is_none());
    assert!(flags.needs_inprocess_rescan() && flags.events_dropped());

    // 2. 仅 mark_meta_dirty() 不应置位 dropped_during_backfill。
    let f_meta = WorkerFlags::new(false);
    let mut init_opt = init_backfill(&store.pool).await?;
    f_meta.mark_meta_dirty();
    let (cache, mut pending, mut deferred) =
        (Mutex::new(HashMap::new()), HashSet::new(), Vec::new());
    let (ack_tx, _ack_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack_tx),
        &mut init_opt,
        &mut deferred,
        (&cache, &Mutex::new(HashSet::new())),
        &mut pending,
        &f_meta,
    )
    .await;
    assert!(
        !init_opt
            .as_ref()
            .expect("init state")
            .dropped_during_backfill
    );
    assert!(!f_meta.events_dropped());
    Ok(())
}

#[tokio::test]
async fn fts_run_worker_retains_waiters_on_err_and_rescan_failure_without_early_ack()
-> Result<(), StoreError> {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot::error::TryRecvError};

    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-rw", "RW_ERR", "/tmp", 1, false))
        .await?;
    store
        .append_event(
            Some("s-rw"),
            Event::UserMessage {
                text: "RW_RETRY_BODY".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    store.flush_search().await;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "CREATE TRIGGER fail_fts_done BEFORE INSERT ON meta \
         WHEN NEW.key = 'fts_backfill_v2_done' \
         BEGIN SELECT RAISE(ABORT, 'injected step err'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;

    let (tx, rx) = mpsc::channel(16);
    let flags = Arc::new(WorkerFlags::new(false));
    let worker = tokio::spawn(run_worker(
        store.pool.clone(),
        rx,
        Arc::new(Mutex::new(HashMap::new())),
        Arc::new(Mutex::new(HashSet::new())),
        Arc::clone(&flags),
        Arc::new(AsyncMutex::new(())),
        Arc::new(Notify::new()),
    ));

    // 1. step_backfill_chunk 遇 Err 时不得提前唤醒 ack1。
    flags.mark_events_dirty();
    let (ack1_tx, mut ack1_rx) = tokio::sync::oneshot::channel();
    let (sync1_tx, sync1_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, ack1_tx)).await.ok();
    tx.send(SearchJob::Flush(false, sync1_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), sync1_rx)
        .await
        .map_err(|_| StoreError::Query("sync1 超时".into()))?
        .map_err(|_| StoreError::Query("sync1 取消".into()))?;
    assert!(matches!(ack1_rx.try_recv(), Err(TryRecvError::Empty)));

    sqlx::query("DROP TRIGGER fail_fts_done")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let (ack2_tx, ack2_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, ack2_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), ack1_rx)
        .await
        .map_err(|_| StoreError::Query("ack1 未唤醒".into()))?
        .map_err(|_| StoreError::Query("ack1 取消".into()))?;
    tokio::time::timeout(Duration::from_secs(3), ack2_rx)
        .await
        .map_err(|_| StoreError::Query("ack2 未唤醒".into()))?
        .map_err(|_| StoreError::Query("ack2 取消".into()))?;
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 2. backfill=None 且 run_inprocess_rescan_outcome 因 DB 错误返回非 Started 时，不得提前唤醒 ack3。
    store
        .save_session(&sample_session("s-rw2", "RW_NEW", "/tmp", 2, false))
        .await?;
    sqlx::query(
        "CREATE TRIGGER fail_meta_upsert BEFORE INSERT ON session_search_docs \
         BEGIN SELECT RAISE(ABORT, 'injected meta err'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    flags.mark_events_dirty();
    let (ack3_tx, mut ack3_rx) = tokio::sync::oneshot::channel();
    let (sync2_tx, sync2_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, ack3_tx)).await.ok();
    tx.send(SearchJob::Flush(false, sync2_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), sync2_rx)
        .await
        .map_err(|_| StoreError::Query("sync2 超时".into()))?
        .map_err(|_| StoreError::Query("sync2 取消".into()))?;
    assert!(matches!(ack3_rx.try_recv(), Err(TryRecvError::Empty)));

    sqlx::query("DROP TRIGGER fail_meta_upsert")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let (ack4_tx, ack4_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, ack4_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), ack3_rx)
        .await
        .map_err(|_| StoreError::Query("ack3 未唤醒".into()))?
        .map_err(|_| StoreError::Query("ack3 取消".into()))?;
    tokio::time::timeout(Duration::from_secs(3), ack4_rx)
        .await
        .map_err(|_| StoreError::Query("ack4 未唤醒".into()))?
        .map_err(|_| StoreError::Query("ack4 取消".into()))?;
    drop(tx);
    tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .map_err(|_| StoreError::Query("worker 停机超时".into()))?
        .map_err(|_| StoreError::Query("worker panic".into()))?;
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );
    Ok(())
}
