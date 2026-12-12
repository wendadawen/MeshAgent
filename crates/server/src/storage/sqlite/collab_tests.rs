use super::tests::sample_session;
use super::*;
use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, SessionStatus};

fn session(id: &str, parent_id: Option<&str>, archived: bool) -> Session {
    let mut s = sample_session(
        id,
        &format!("会话-{id}"),
        &format!("/work/{id}"),
        20,
        archived,
    );
    s.external_id = Some(format!("ext-{id}"));
    s.parent_id = parent_id.map(str::to_owned);
    s.created_at = 10;
    s
}

fn turn(
    id: &str,
    parent_id: &str,
    child_id: &str,
    round: u32,
    status: CollabTurnStatus,
) -> CollabTurn {
    CollabTurn {
        turn_id: id.to_owned(),
        parent_id: parent_id.to_owned(),
        child_id: child_id.to_owned(),
        round,
        status,
        start_seq: None,
        end_seq: None,
        summary: Some("不应落盘的摘要".into()),
        error: None,
        handled_at: None,
        created_at: 100 + i64::from(round),
        finished_at: None,
    }
}

async fn seed(store: &SqliteStore, rows: &[(&str, Option<&str>, bool)]) -> Result<(), StoreError> {
    for &(id, parent, archived) in rows {
        store.save_session(&session(id, parent, archived)).await?;
    }
    Ok(())
}

fn seqs(events: &[EventEnvelope]) -> Vec<u64> {
    events.iter().map(|e| e.seq).collect()
}

fn assert_conflict<T>(res: Result<T, StoreError>) {
    assert!(matches!(res, Err(StoreError::Conflict(_))));
}

async fn append_text(store: &SqliteStore, session_id: &str, text: &str) -> Result<u64, StoreError> {
    let ev = Event::TextDelta { text: text.into() };
    Ok(store.append_event(Some(session_id), ev).await?.seq)
}

#[tokio::test]
async fn upsert_guards_identity_terminal_state_and_idempotency() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("p2", None, false),
            ("p-arch", None, true),
            ("c1", Some("p1"), false),
            ("c-arch", Some("p1"), true),
            ("c-under-arch", Some("p-arch"), false),
            ("c-grand", Some("c1"), false),
        ],
    )
    .await?;

    // 首次 INSERT 归属与归档反向校验：缺会话、错父、归档父/子、非顶层父均拒绝。
    for bad in [
        turn("bad-miss", "p1", "missing", 1, CollabTurnStatus::Running),
        turn("bad-parent", "p2", "c1", 1, CollabTurnStatus::Running),
        turn(
            "bad-arch-p",
            "p-arch",
            "c-under-arch",
            1,
            CollabTurnStatus::Running,
        ),
        turn("bad-arch-c", "p1", "c-arch", 1, CollabTurnStatus::Running),
        turn("bad-nested", "c1", "c-grand", 1, CollabTurnStatus::Running),
    ] {
        assert_conflict(store.upsert_collab_turn(&bad).await);
    }

    let mut t1 = turn("t1", "p1", "c1", 1, CollabTurnStatus::Running);
    let inserted = store.upsert_collab_turn(&t1).await?;
    assert_eq!(inserted.summary, None, "collab_turns 不应持久化原文/摘要");

    // 显式处理回执不得消费 Running 轮次。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into()], 150)
            .await?,
        0
    );

    // 推进 Running：补齐 start_seq，保留原始 created_at。
    t1.start_seq = Some(10);
    t1.created_at = 999;
    let started = store.upsert_collab_turn(&t1).await?;
    assert_eq!(started.start_seq, Some(10));
    assert_eq!(started.created_at, 101);
    assert_eq!(started.handled_at, None);

    // 身份篡改（父/子/轮号任一变化）必须拒绝。
    let mut wrong_parent = t1.clone();
    wrong_parent.parent_id = "p2".into();
    let mut wrong_child = t1.clone();
    wrong_child.child_id = "c2".into();
    let mut wrong_round = t1.clone();
    wrong_round.round = 2;
    for bad in [&wrong_parent, &wrong_child, &wrong_round] {
        assert_conflict(store.upsert_collab_turn(bad).await);
    }

    // 无效区间拒绝。
    let mut bad_range = t1.clone();
    bad_range.status = CollabTurnStatus::Done;
    bad_range.end_seq = Some(5);
    assert!(matches!(
        store.upsert_collab_turn(&bad_range).await,
        Err(StoreError::Codec(_))
    ));

    // 正常推进到 Done（不传 start_seq 时自动保留既有 start_seq）。
    let mut done = turn("t1", "p1", "c1", 1, CollabTurnStatus::Done);
    done.end_seq = Some(25);
    done.finished_at = Some(200);
    let finished = store.upsert_collab_turn(&done).await?;
    assert_eq!(finished.status, CollabTurnStatus::Done);
    assert_eq!(finished.start_seq, Some(10));
    assert_eq!(finished.end_seq, Some(25));
    assert_eq!(finished.finished_at, Some(200));

    // 确认处理时间后，重复写入相同终态幂等且绝不清空或覆盖 handled_at。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into()], 300)
            .await?,
        1
    );
    let mut replay = done.clone();
    replay.handled_at = Some(999);
    let replayed = store.upsert_collab_turn(&replay).await?;
    assert_eq!(replayed.handled_at, Some(300));

    // 终态不可回退为 Running，也不可改写为其他终态或扩大 end_seq。
    let mut to_err = done.clone();
    to_err.status = CollabTurnStatus::Error;
    to_err.error = Some("boom".into());
    let mut wider = done.clone();
    wider.end_seq = Some(30);
    for bad in [&t1, &to_err, &wider] {
        assert_conflict(store.upsert_collab_turn(bad).await);
    }

    // 校验空标识拒绝。
    let empty_id = turn(" ", "p1", "c1", 1, CollabTurnStatus::Running);
    assert!(matches!(
        store.upsert_collab_turn(&empty_id).await,
        Err(StoreError::Codec(_))
    ));
    Ok(())
}

#[tokio::test]
async fn list_and_mark_handled_enforce_parent_isolation_and_idempotency() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("p2", None, false),
            ("c1", Some("p1"), false),
            ("c2", Some("p1"), false),
            ("c9", Some("p2"), false),
        ],
    )
    .await?;
    for (id, p, c, round, status, created_at, err) in [
        ("t1", "p1", "c1", 1, CollabTurnStatus::Done, 100, None),
        (
            "t2",
            "p1",
            "c1",
            2,
            CollabTurnStatus::Error,
            110,
            Some("failed"),
        ),
        ("t3", "p1", "c2", 1, CollabTurnStatus::Done, 105, None),
        ("t4", "p2", "c9", 1, CollabTurnStatus::Done, 102, None),
    ] {
        let mut item = turn(id, p, c, round, status);
        item.created_at = created_at;
        item.error = err.map(str::to_owned);
        store.upsert_collab_turn(&item).await?;
    }

    let p1_all = store.list_collab_turns("p1", None, false).await?;
    assert_eq!(
        p1_all
            .iter()
            .map(|t| t.turn_id.as_str())
            .collect::<Vec<_>>(),
        vec!["t1", "t3", "t2"]
    );
    assert_eq!(
        store
            .list_collab_turns("p1", Some("c1"), false)
            .await?
            .len(),
        2
    );
    assert!(
        store
            .list_collab_turns("p1", Some("c9"), false)
            .await?
            .is_empty()
    );

    // 空列表无操作；跨父确认与重复 ID 仅确认 p1 自己的 t1，不触碰 p2。
    assert_eq!(store.mark_collab_turns_handled("p1", &[], 500).await?, 0);
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into(), "t1".into(), "t4".into()], 500)
            .await?,
        1
    );
    assert_eq!(
        store.list_collab_turns("p2", None, true).await?[0].handled_at,
        None
    );

    // 再次确认 t1 不覆盖原 handled_at=500，只新增确认 t2。
    assert_eq!(
        store
            .mark_collab_turns_handled("p1", &["t1".into(), "t2".into()], 800)
            .await?,
        1
    );
    let c1_turns = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(
        (c1_turns[0].handled_at, c1_turns[1].handled_at),
        (Some(500), Some(800))
    );
    let unhandled = store.list_collab_turns("p1", None, true).await?;
    assert_eq!(unhandled.len(), 1);
    assert_eq!(unhandled[0].turn_id, "t3");
    Ok(())
}

#[tokio::test]
async fn list_session_events_range_supports_bounds_and_pagination() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    let s1 = append_text(&store, "c1", "e1").await?;
    let _other = append_text(&store, "c2", "other").await?;
    let s2 = append_text(&store, "c1", "e2").await?;
    let s3 = append_text(&store, "c1", "e3").await?;
    let s4 = append_text(&store, "c1", "e4").await?;
    let s5 = append_text(&store, "c1", "e5").await?;

    let page1 = store
        .list_session_events_range("c1", Some(s2), Some(s4), 2)
        .await?;
    assert_eq!(seqs(&page1), vec![s2, s3]);
    let page2 = store
        .list_session_events_range("c1", page1.last().map(|e| e.seq + 1), Some(s4), 2)
        .await?;
    assert_eq!(seqs(&page2), vec![s4]);

    assert_eq!(
        seqs(
            &store
                .list_session_events_range("c1", None, Some(s2), 10)
                .await?
        ),
        vec![s1, s2]
    );
    assert_eq!(
        seqs(
            &store
                .list_session_events_range("c1", Some(s4), None, 10)
                .await?
        ),
        vec![s4, s5]
    );
    assert_eq!(
        store
            .list_session_events_range("c1", None, None, 10)
            .await?
            .len(),
        5
    );
    assert!(
        store
            .list_session_events_range("c1", Some(s4), Some(s2), 10)
            .await?
            .is_empty()
    );
    assert!(
        store
            .list_session_events_range("c1", Some(s1), Some(s5), 0)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn auto_continue_paused_and_restart_preserve_unhandled_terminal_turns()
-> Result<(), StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-collab-restart-{}", uuid::Uuid::new_v4()));
    let store = SqliteStore::open(&dir).await?;
    let mut parent = session("p1", None, false);
    store.save_session(&parent).await?;
    seed(
        &store,
        &[("c1", Some("p1"), false), ("c-empty", Some("p1"), false)],
    )
    .await?;

    assert!(!store.is_auto_continue_paused("missing").await?);
    assert!(!store.set_auto_continue_paused("missing", true).await?);
    assert!(!store.is_auto_continue_paused("p1").await?);
    assert!(store.set_auto_continue_paused("p1", true).await?);
    assert!(store.is_auto_continue_paused("p1").await?);

    // 常规 save_session / save_session_events 不能抹掉 auto_continue_paused。
    parent.title = "更新标题".into();
    store.save_session(&parent).await?;
    store
        .save_session_events(&parent, vec![Event::SessionCleared])
        .await?;
    assert!(store.is_auto_continue_paused("p1").await?);

    let c1_s1 = append_text(&store, "c1", "done-output").await?;
    let c1_s2 = append_text(&store, "c1", "running-output").await?;

    let mut done_unhandled = turn("t-done", "p1", "c1", 1, CollabTurnStatus::Done);
    done_unhandled.start_seq = Some(c1_s1);
    done_unhandled.end_seq = Some(c1_s1);
    done_unhandled.finished_at = Some(150);
    store.upsert_collab_turn(&done_unhandled).await?;

    let mut running = turn("t-run", "p1", "c1", 2, CollabTurnStatus::Running);
    running.start_seq = Some(c1_s2);
    store.upsert_collab_turn(&running).await?;

    let mut running_no_ev = turn("t-run-noev", "p1", "c-empty", 1, CollabTurnStatus::Running);
    running_no_ev.start_seq = Some(99);
    store.upsert_collab_turn(&running_no_ev).await?;

    drop(store);

    // 模拟 Hub 重启：即使 sessions 全是 Idle，也必须闭合遗留 Running 轮次，
    // 且保持重启中断与已处理独立、保留未处理终态和 auto_continue_paused。
    let reopened = SqliteStore::open(&dir).await?;
    let reset = reopened.reset_busy_sessions(900).await?;
    assert!(reset.is_empty());
    assert!(reopened.is_auto_continue_paused("p1").await?);

    let turns = reopened.list_collab_turns("p1", None, false).await?;
    let find = |id: &str| turns.iter().find(|t| t.turn_id == id).cloned();
    let t_done = find("t-done").ok_or_else(|| StoreError::NotFound("t-done".into()))?;
    assert_eq!(t_done.status, CollabTurnStatus::Done);
    assert_eq!(t_done.handled_at, None, "重启前未处理终态不得被标为已处理");

    let t_run = find("t-run").ok_or_else(|| StoreError::NotFound("t-run".into()))?;
    assert_eq!(t_run.status, CollabTurnStatus::Interrupted);
    assert_eq!(t_run.end_seq, Some(c1_s2));
    assert_eq!(t_run.finished_at, Some(900));
    assert_eq!(t_run.handled_at, None, "恢复中断与已处理相互独立");

    let t_noev = find("t-run-noev").ok_or_else(|| StoreError::NotFound("t-run-noev".into()))?;
    assert_eq!(t_noev.status, CollabTurnStatus::Interrupted);
    assert_eq!(
        t_noev.end_seq,
        Some(99),
        "无后续事件时 end_seq 不得小于 start_seq"
    );

    assert!(reopened.set_auto_continue_paused("p1", false).await?);
    assert!(!reopened.is_auto_continue_paused("p1").await?);

    drop(reopened);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn detach_collab_child_is_atomic_truncates_scope_and_handles_legacy() -> Result<(), StoreError>
{
    let store = SqliteStore::open_in_memory().await?;
    seed(
        &store,
        &[
            ("p1", None, false),
            ("c1", Some("p1"), false),
            ("c-arch", Some("p1"), true),
        ],
    )
    .await?;

    let e1 = append_text(&store, "c1", "r1").await?;
    let e2 = append_text(&store, "c1", "r2-before-detach").await?;

    let mut r1 = turn("t-r1", "p1", "c1", 1, CollabTurnStatus::Done);
    r1.start_seq = Some(e1);
    r1.end_seq = Some(e1);
    r1.handled_at = Some(123);
    r1.finished_at = Some(120);
    store.upsert_collab_turn(&r1).await?;

    let mut r2 = turn("t-r2", "p1", "c1", 2, CollabTurnStatus::Running);
    r2.start_seq = Some(e2);
    store.upsert_collab_turn(&r2).await?;

    // 错误路径必须整体回滚：错父、已归档、cutoff_seq < start_seq。
    assert_conflict(store.detach_collab_child("p2", "c1", e2, 500).await);
    assert_conflict(store.detach_collab_child("p1", "c-arch", e2, 500).await);
    assert!(matches!(
        store.detach_collab_child("p1", "c1", e2 - 1, 500).await,
        Err(StoreError::Codec(_))
    ));
    assert_eq!(
        store.get_session("c1").await?.and_then(|s| s.parent_id),
        Some("p1".into())
    );
    assert_eq!(
        store.list_collab_turns("p1", Some("c1"), true).await?.len(),
        1
    );

    // 正常脱离：原子截断 Running、标记未处理轮次、保留旧 handled_at、清 parent_id。
    let detached = store.detach_collab_child("p1", "c1", e2, 600).await?;
    assert_eq!(detached.parent_id, None);
    assert_eq!(detached.cwd.as_deref(), Some("/work/c1"));
    assert_eq!(detached.external_id.as_deref(), Some("ext-c1"));
    assert!(store.list_child_sessions("p1", false).await?.is_empty());

    // 脱离后子会话继续产生新事件，旧快照区间不得泄露新内容，且迟到完成事件不得覆盖终态。
    let e_after = append_text(&store, "c1", "independent-after-detach").await?;
    assert!(e_after > e2);
    let turns = store.list_collab_turns("p1", Some("c1"), false).await?;
    assert_eq!(
        (turns.len(), turns[0].handled_at, turns[0].end_seq),
        (2, Some(123), Some(e1))
    );
    assert_eq!(
        (turns[1].status, turns[1].end_seq, turns[1].handled_at),
        (CollabTurnStatus::Interrupted, Some(e2), Some(600))
    );
    let pending = store.list_collab_turns("p1", Some("c1"), true).await?;
    assert!(pending.is_empty());
    let readable = store
        .list_session_events_range("c1", turns[1].start_seq, turns[1].end_seq, 50)
        .await?;
    assert_eq!(seqs(&readable), vec![e2]);

    let mut late_finish = r2.clone();
    late_finish.status = CollabTurnStatus::Done;
    late_finish.end_seq = Some(e_after);
    assert_conflict(store.upsert_collab_turn(&late_finish).await);
    let post_detach = turn("t-after-detach", "p1", "c1", 3, CollabTurnStatus::Running);
    assert_conflict(store.upsert_collab_turn(&post_detach).await);
    assert_conflict(store.detach_collab_child("p1", "c1", e_after, 700).await);

    // 无轮次旧版子会话脱离：自动补记一条已处理的历史快照行，且 cutoff_seq=0 不泄露后续事件。
    let mut legacy = session("c-legacy", Some("p1"), false);
    legacy.status = SessionStatus::Running;
    store.save_session(&legacy).await?;
    let detached_legacy = store.detach_collab_child("p1", "c-legacy", 0, 750).await?;
    assert_eq!(detached_legacy.parent_id, None);
    let _later = append_text(&store, "c-legacy", "after-zero-cutoff").await?;
    let snap = store
        .list_collab_turns("p1", Some("c-legacy"), false)
        .await?;
    assert_eq!(snap.len(), 1);
    assert_eq!(
        (
            snap[0].status,
            snap[0].start_seq,
            snap[0].end_seq,
            snap[0].handled_at
        ),
        (CollabTurnStatus::Interrupted, None, Some(0), Some(750))
    );
    let zero_ev = store
        .list_session_events_range("c-legacy", snap[0].start_seq, snap[0].end_seq, 10)
        .await?;
    assert!(zero_ev.is_empty());
    Ok(())
}

#[tokio::test]
async fn migrates_legacy_db_archived_children_and_uses_indexes() -> Result<(), StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-collab-legacy-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    let db_path = dir.join("mesh.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;

    // 构造不含 collab_turns 和 auto_continue_paused 的旧版库，并写入已归档与活跃子会话。
    for ddl in [
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
         model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, status TEXT NOT NULL, \
         external_id TEXT, parent_id TEXT, archived INTEGER NOT NULL, context_used INTEGER, \
         context_limit INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, \
         updated_at INTEGER NOT NULL, effort TEXT, fast INTEGER NOT NULL DEFAULT 0, \
         thinking INTEGER NOT NULL DEFAULT 0, worktree_branch TEXT, roster_row_id TEXT)",
        "CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
         session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)",
        "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, parent_id, archived, created_at, updated_at) VALUES
         ('p1', '主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 0, 10, 20),
         ('c-old-arch', '旧归档子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 1, 11, 30),
         ('c-old-live', '旧活跃子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 12, 31)",
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES
         (100, 'c-old-arch', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"old\"}')",
    ] {
        sqlx::query(ddl).execute(&pool).await.map_err(query_err)?;
    }
    pool.close().await;

    let store = SqliteStore::open(&dir).await?;
    assert!(!store.is_auto_continue_paused("p1").await?);
    assert_eq!(store.list_child_sessions("p1", true).await?.len(), 2);
    assert_eq!(store.list_child_sessions("p1", false).await?.len(), 1);

    let migrated = store.list_collab_turns("p1", None, false).await?;
    assert_eq!(migrated.len(), 1);
    assert_eq!(
        (
            migrated[0].child_id.as_str(),
            migrated[0].status,
            migrated[0].end_seq,
            migrated[0].handled_at
        ),
        ("c-old-arch", CollabTurnStatus::Done, Some(1), Some(30))
    );
    assert!(store.list_collab_turns("p1", None, true).await?.is_empty());

    // 核验关键查询全部命中索引，不扫描全表。
    for query in [
        "EXPLAIN QUERY PLAN SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = 'c-old-arch' AND seq >= 1 AND seq <= 10 ORDER BY seq ASC LIMIT 10",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
         WHERE parent_id = 'p1' ORDER BY created_at ASC, round ASC, turn_id ASC",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
         WHERE parent_id = 'p1' AND child_id = 'c-old-arch' ORDER BY created_at ASC, round ASC, turn_id ASC",
        "EXPLAIN QUERY PLAN SELECT id FROM sessions WHERE parent_id = 'p1'",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns WHERE status = 'running'",
    ] {
        let plans: Vec<(i64, i64, i64, String)> = sqlx::query_as(query)
            .fetch_all(&store.pool)
            .await
            .map_err(query_err)?;
        let summary = plans
            .into_iter()
            .map(|r| r.3)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            summary.contains("USING INDEX") || summary.contains("USING COVERING INDEX"),
            "{query} -> {summary}"
        );
        assert!(!summary.contains("SCAN "), "全表扫描: {query} -> {summary}");
    }

    // 重复打开幂等，不重复生成迁移行。
    drop(store);
    let reopened = SqliteStore::open(&dir).await?;
    let reopened_turns = reopened.list_collab_turns("p1", None, false).await?;
    assert_eq!(reopened_turns.len(), 1);
    drop(reopened);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
