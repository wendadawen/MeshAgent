//! 全文搜索收敛与数据库实例锁回归单测（零固定 `sleep` 同步）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mesh_protocol::Event;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot::error::TryRecvError};

use super::SqliteStore;
use super::codec::query_err;
use super::search::BACKFILL_DONE_KEY;
use super::search_backfill::{handle_job, init_backfill, step_backfill_chunk};
use super::search_flags::{RescanOutcome, WorkerFlags, run_inprocess_rescan_outcome};
use super::search_worker::{SearchJob, run_worker};
use super::test_support::{TempDir, sample_session};
use crate::storage::StoreError;

#[tokio::test]
async fn fts_flush_else_clean_rescan_drops_outer_wakes_waiters_and_keeps_done()
-> Result<(), StoreError> {
    for wait_backfill in [true, false] {
        let store = SqliteStore::open_in_memory().await?;
        store
            .save_session(&sample_session("s-r6", "CLEAN_ELSE", "/tmp", 1, false))
            .await?;
        store
            .append_event(
                Some("s-r6"),
                Event::UserMessage {
                    text: "CLEAN_ELSE_BODY".into(),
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

        let mut outer = init_backfill(&store.pool).await?.expect("outer backfill");
        let (w0_tx, mut w0_rx) = tokio::sync::oneshot::channel();
        outer.waiters.push(w0_tx);
        outer.dropped_during_backfill = true;
        let mut state_opt = Some(outer);

        let flags = WorkerFlags::new(false);
        flags.mark_events_dirty();
        let (w1_tx, mut w1_rx) = tokio::sync::oneshot::channel();
        let (cache, mut pending, mut deferred) =
            (Mutex::new(HashMap::new()), HashSet::new(), Vec::new());
        handle_job(
            &store.pool,
            SearchJob::Flush(wait_backfill, w1_tx),
            &mut state_opt,
            &mut deferred,
            (&cache, &Mutex::new(HashSet::new())),
            &mut pending,
            &flags,
        )
        .await;

        assert!(
            state_opt.is_none(),
            "wait_backfill={wait_backfill} 干净 rescan 后必须丢弃过期 outer"
        );
        assert_eq!(w0_rx.try_recv(), Ok(()));
        assert_eq!(w1_rx.try_recv(), Ok(()));
        assert!(!flags.has_any_dirty());
        assert_eq!(
            store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
            Some("1")
        );
    }
    Ok(())
}

#[tokio::test]
async fn fts_empty_converged_drops_outer_in_both_empty_and_orphan_event_paths()
-> Result<(), StoreError> {
    // 路径 A：空库 + outer.dropped_during_backfill=true -> 必须丢弃 outer 并保持 done="1"。
    let empty_store = SqliteStore::open_in_memory().await?;
    empty_store
        .save_session(&sample_session("s-e1", "E1", "/tmp", 1, false))
        .await?;
    empty_store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&empty_store.pool)
        .await
        .map_err(query_err)?;
    let mut outer_a = init_backfill(&empty_store.pool).await?.expect("outer_a");
    let (w0a_tx, mut w0a_rx) = tokio::sync::oneshot::channel();
    outer_a.waiters.push(w0a_tx);
    outer_a.dropped_during_backfill = true;
    sqlx::query("DELETE FROM sessions")
        .execute(&empty_store.pool)
        .await
        .map_err(query_err)?;
    let flags_a = WorkerFlags::new(false);
    flags_a.mark_events_dirty();
    let (w1a_tx, mut w1a_rx) = tokio::sync::oneshot::channel();
    let (mut state_a, mut def_a) = (Some(outer_a), Vec::new());
    handle_job(
        &empty_store.pool,
        SearchJob::Flush(true, w1a_tx),
        &mut state_a,
        &mut def_a,
        (&Mutex::new(HashMap::new()), &Mutex::new(HashSet::new())),
        &mut HashSet::new(),
        &flags_a,
    )
    .await;
    assert!(state_a.is_none());
    assert_eq!((w0a_rx.try_recv(), w1a_rx.try_recv()), (Ok(()), Ok(())));
    assert!(!flags_a.has_any_dirty());
    assert_eq!(
        empty_store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 路径 B：含孤儿事件 + outer.dropped_during_backfill=false -> 必须丢弃 outer 且绝不误标 done="1"。
    let orphan_store = SqliteStore::open_in_memory().await?;
    orphan_store
        .save_session(&sample_session("s-e2", "E2", "/tmp", 1, false))
        .await?;
    orphan_store
        .append_event(
            Some("orphan-only"),
            Event::UserMessage {
                text: "ORPHAN_KEEP".into(),
                images: vec![],
                send_key: None,
            },
        )
        .await?;
    orphan_store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&orphan_store.pool)
        .await
        .map_err(query_err)?;
    let mut outer_b = init_backfill(&orphan_store.pool).await?.expect("outer_b");
    let (w0b_tx, mut w0b_rx) = tokio::sync::oneshot::channel();
    outer_b.waiters.push(w0b_tx);
    outer_b.dropped_during_backfill = false;
    sqlx::query("DELETE FROM sessions")
        .execute(&orphan_store.pool)
        .await
        .map_err(query_err)?;
    let flags_b = WorkerFlags::new(false);
    flags_b.mark_meta_dirty();
    let (w1b_tx, mut w1b_rx) = tokio::sync::oneshot::channel();
    let (mut state_b, mut def_b) = (Some(outer_b), Vec::new());
    handle_job(
        &orphan_store.pool,
        SearchJob::Flush(true, w1b_tx),
        &mut state_b,
        &mut def_b,
        (&Mutex::new(HashMap::new()), &Mutex::new(HashSet::new())),
        &mut HashSet::new(),
        &flags_b,
    )
    .await;
    assert!(state_b.is_none());
    assert_eq!((w0b_rx.try_recv(), w1b_rx.try_recv()), (Ok(()), Ok(())));
    assert!(!flags_b.has_any_dirty());
    assert!(orphan_store.get_meta(BACKFILL_DONE_KEY).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn fts_zero_top_level_sessions_converges_and_prunes_held_closed_waiter()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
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

    // 1. 零顶层会话且零事件：mark_events_dirty() 后 Flush(true) 立即收敛并写 done=1。
    flags.mark_events_dirty();
    let (ack1_tx, ack1_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, ack1_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), ack1_rx)
        .await
        .map_err(|_| StoreError::Query("空库 Flush(true) 超时".into()))?
        .map_err(|_| StoreError::Query("空库 ack1 取消".into()))?;
    assert!(!flags.has_any_dirty());
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 2. 注入 DB 错误让 waiter 真实滞留 deferred_waiters，再关闭接收端触发 retain(|w| !w.is_closed())。
    store
        .save_session(&sample_session("s-prune", "PRUNE", "/tmp", 2, false))
        .await?;
    sqlx::query(
        "CREATE TRIGGER fail_docs_prune BEFORE INSERT ON session_search_docs \
         BEGIN SELECT RAISE(ABORT, 'injected prune err'); END",
    )
    .execute(&store.pool)
    .await
    .map_err(query_err)?;
    flags.mark_events_dirty();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(true, held_tx)).await.ok();
    let (sync1_tx, sync1_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(false, sync1_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), sync1_rx)
        .await
        .map_err(|_| StoreError::Query("sync1 超时".into()))?
        .map_err(|_| StoreError::Query("sync1 取消".into()))?;
    // 此时 held_tx 已真实进入 deferred_waiters（未提前送达）；关闭接收端后下一轮必须剪枝并正常响应 sync2。
    assert!(held_rx.is_empty());
    drop(held_rx);
    let (sync2_tx, sync2_rx) = tokio::sync::oneshot::channel();
    tx.send(SearchJob::Flush(false, sync2_tx)).await.ok();
    tokio::time::timeout(Duration::from_secs(3), sync2_rx)
        .await
        .map_err(|_| StoreError::Query("sync2 超时".into()))?
        .map_err(|_| StoreError::Query("sync2 取消".into()))?;
    assert!(flags.has_any_dirty());
    drop(tx);
    tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .map_err(|_| StoreError::Query("worker 停机超时".into()))?
        .map_err(|_| StoreError::Query("worker panic".into()))?;
    Ok(())
}

#[tokio::test]
async fn fts_meta_only_dirty_during_active_rescan_and_paused_skip_empty_clear()
-> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    store
        .save_session(&sample_session("s-meta-r6", "META_R6", "/tmp", 1, false))
        .await?;
    store
        .append_event(
            Some("s-meta-r6"),
            Event::UserMessage {
                text: "META_R6_BODY".into(),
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

    // 1. 活跃 rescan（由 run_inprocess_rescan_outcome 启动）中途仅触发 mark_meta_dirty() 时仍正常收敛写 done="1"。
    let f_real = WorkerFlags::new(false);
    f_real.mark_events_dirty();
    let RescanOutcome::Started(real_box) = run_inprocess_rescan_outcome(&store.pool, &f_real).await
    else {
        return Err(StoreError::Query("预期启动真实 rescan".into()));
    };
    let mut real_outer = *real_box;
    let (rw0_tx, mut rw0_rx) = tokio::sync::oneshot::channel();
    real_outer.waiters.push(rw0_tx);
    f_real.mark_meta_dirty();
    let (mut state_real, mut def_real) = (Some(real_outer), Vec::new());
    let (rw1_tx, mut rw1_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, rw1_tx),
        &mut state_real,
        &mut def_real,
        (&Mutex::new(HashMap::new()), &Mutex::new(HashSet::new())),
        &mut HashSet::new(),
        &f_real,
    )
    .await;
    assert!(state_real.is_none());
    assert_eq!((rw0_rx.try_recv(), rw1_rx.try_recv()), (Ok(()), Ok(())));
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 2. MetaDoneOrRetry 分支：刷新 meta 后清除过期 rescan_snapshot，最终 step_backfill_chunk 写入 done="1"。
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let mut outer = init_backfill(&store.pool).await?.expect("outer");
    let flags = WorkerFlags::new(false);
    flags.mark_meta_dirty();
    outer.rescan_snapshot = flags.snapshot_rescan();
    flags.mark_meta_dirty();
    let (mut state_opt, mut deferred) = (Some(outer), Vec::new());
    let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel();
    handle_job(
        &store.pool,
        SearchJob::Flush(true, ack_tx),
        &mut state_opt,
        &mut deferred,
        (&Mutex::new(HashMap::new()), &Mutex::new(HashSet::new())),
        &mut HashSet::new(),
        &flags,
    )
    .await;
    assert!(!flags.has_any_dirty());
    let state = state_opt.as_mut().expect("outer retained");
    assert!(state.rescan_snapshot.is_none() && !state.dropped_during_backfill);
    assert!(matches!(ack_rx.try_recv(), Err(TryRecvError::Empty)));
    assert!(step_backfill_chunk(&store.pool, state, &flags).await?);
    assert_eq!(
        store.get_meta(BACKFILL_DONE_KEY).await?.as_deref(),
        Some("1")
    );

    // 3. paused_for_compact=true 时跳过 clear_empty_rescan 不写标记。
    sqlx::query("DELETE FROM sessions")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM meta WHERE key = ?")
        .bind(BACKFILL_DONE_KEY)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let f_pause = WorkerFlags::new(false);
    f_pause.mark_events_dirty();
    f_pause
        .paused_for_compact
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(matches!(
        run_inprocess_rescan_outcome(&store.pool, &f_pause).await,
        RescanOutcome::MetaDoneOrRetry
    ));
    assert!(f_pause.has_any_dirty());
    assert!(store.get_meta(BACKFILL_DONE_KEY).await?.is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn db_lock_tightens_mode_and_rejects_symlink_or_hardlink() -> Result<(), StoreError> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = TempDir::new("db-lock-hardening")?;
    let lock_path = dir.0.join("mesh.db.lock");
    std::fs::write(&lock_path, b"").map_err(|e| StoreError::Query(e.to_string()))?;
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| StoreError::Query(e.to_string()))?;
    let lock = SqliteStore::acquire_db_lock(&dir.0)?;
    let mode = std::fs::symlink_metadata(&lock_path)
        .map_err(|e| StoreError::Query(e.to_string()))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(lock);

    let hard = dir.0.join("mesh.db.lock.hard");
    std::fs::hard_link(&lock_path, &hard).map_err(|e| StoreError::Query(e.to_string()))?;
    assert!(SqliteStore::acquire_db_lock(&dir.0).is_err());
    std::fs::remove_file(&hard).map_err(|e| StoreError::Query(e.to_string()))?;

    std::fs::remove_file(&lock_path).map_err(|e| StoreError::Query(e.to_string()))?;
    let target = dir.0.join("real.lock");
    std::fs::write(&target, b"").map_err(|e| StoreError::Query(e.to_string()))?;
    symlink(&target, &lock_path).map_err(|e| StoreError::Query(e.to_string()))?;
    assert!(SqliteStore::acquire_db_lock(&dir.0).is_err());
    Ok(())
}
