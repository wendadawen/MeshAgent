//! 旧版数据库协作只读快照迁移测试（全部使用合成临时库，绝不触碰用户数据库）。

use std::path::PathBuf;

use mesh_protocol::{
    CollabTurn,
    CollabTurnStatus::{Done, Error, Interrupted},
    PermissionMode,
};

use super::super::*;
use super::{append_text, seqs, session};

const LEGACY_SESSIONS_DDL: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, \
     provider TEXT NOT NULL, model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
     status TEXT NOT NULL, external_id TEXT, parent_id TEXT, archived INTEGER NOT NULL, \
     context_used INTEGER, context_limit INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, \
     updated_at INTEGER NOT NULL, effort TEXT, fast INTEGER NOT NULL DEFAULT 0, \
     thinking INTEGER NOT NULL DEFAULT 0, worktree_branch TEXT, roster_row_id TEXT)";

const LEGACY_EVENTS_DDL: &str = "CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, \
     ts INTEGER NOT NULL, session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)";

struct TempDb(PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn open_legacy(tag: &str, stmts: &[&str]) -> Result<(TempDb, SqliteStore), StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-collab-{tag}-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    let guard = TempDb(dir);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(guard.0.join("mesh.db"))
                .create_if_missing(true),
        )
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    for sql in [LEGACY_SESSIONS_DDL, LEGACY_EVENTS_DDL]
        .into_iter()
        .chain(stmts.iter().copied())
    {
        sqlx::query(sql).execute(&pool).await.map_err(query_err)?;
    }
    pool.close().await;
    let store = SqliteStore::open(&guard.0).await?;
    Ok((guard, store))
}

fn find_turn<'a>(turns: &'a [CollabTurn], child_id: &str) -> Result<&'a CollabTurn, StoreError> {
    turns
        .iter()
        .find(|t| t.child_id == child_id)
        .ok_or_else(|| StoreError::NotFound(format!("缺少迁移快照: {child_id}")))
}

async fn only_turn(
    store: &SqliteStore,
    parent: &str,
    child: Option<&str>,
) -> Result<CollabTurn, StoreError> {
    let mut turns = store.list_collab_turns(parent, child, false).await?;
    assert_eq!(turns.len(), 1);
    Ok(turns.remove(0))
}

fn session_ev_sql(id: &str) -> Result<String, StoreError> {
    let raw = serde_json::to_string(&Event::SessionUpdated {
        session: Box::new(session(id, Some("p1"), false)),
    })
    .map_err(codec_err)?;
    Ok(raw.replace('\'', "''"))
}

async fn assert_uses_indexes(store: &SqliteStore, queries: &[&str]) -> Result<(), StoreError> {
    for &query in queries {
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
    Ok(())
}

#[tokio::test]
async fn migrates_legacy_db_archived_children_and_uses_indexes() -> Result<(), StoreError> {
    // 构造不含 collab_turns 和 auto_continue_paused 的旧版库，并写入已归档与活跃子会话。
    let (db, store) = open_legacy(
        "legacy",
        &[
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, parent_id, archived, created_at, updated_at) VALUES
             ('p1', '主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 0, 10, 20),
             ('c-old-arch', '旧归档子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 1, 11, 30),
             ('c-old-live', '旧活跃子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 12, 31)",
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES
             (100, 'c-old-arch', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"old\"}')",
        ],
    )
    .await?;

    assert!(!store.is_auto_continue_paused("p1").await?);
    assert_eq!(store.list_child_sessions("p1", true).await?.len(), 2);
    assert_eq!(store.list_child_sessions("p1", false).await?.len(), 1);

    let t = only_turn(&store, "p1", None).await?;
    assert_eq!(
        (t.child_id.as_str(), t.status, t.end_seq, t.handled_at),
        ("c-old-arch", Done, Some(1), Some(30))
    );
    assert!(store.list_collab_turns("p1", None, true).await?.is_empty());

    // 核验关键查询全部命中索引，不扫描全表。
    assert_uses_indexes(
        &store,
        &[
            "EXPLAIN QUERY PLAN SELECT seq, ts, session_id, payload_json FROM events \
             WHERE session_id = 'c-old-arch' AND seq >= 1 AND seq <= 10 ORDER BY seq ASC LIMIT 10",
            "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
             WHERE parent_id = 'p1' ORDER BY created_at ASC, round ASC, turn_id ASC",
            "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
             WHERE parent_id = 'p1' AND child_id = 'c-old-arch' ORDER BY created_at ASC, round ASC, turn_id ASC",
            "EXPLAIN QUERY PLAN SELECT id FROM sessions WHERE parent_id = 'p1'",
            "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns WHERE status = 'running'",
        ],
    )
    .await?;

    // 重复打开幂等，不重复生成迁移行。
    drop(store);
    let reopened = SqliteStore::open(&db.0).await?;
    let _ = only_turn(&reopened, "p1", None).await?;
    Ok(())
}

#[tokio::test]
async fn migrates_unarchived_legacy_children_with_history_and_fixes_cutoffs()
-> Result<(), StoreError> {
    let insert_events = format!(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES
         (100, 'p1', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"parent\"}}'),
         (101, 'c-live-done', 'session_updated', '{}'),
         (102, 'c-live-done', 'user_message', '{{\"type\":\"user_message\",\"text\":\"task\"}}'),
         (103, 'c-live-done', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"done-reply\"}}'),
         (104, 'c-live-err', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"err-reply\"}}'),
         (105, 'c-live-run', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"partial\"}}'),
         (106, 'c-live-meta', 'session_updated', '{}'),
         (107, 'c-live-meta', 'queue_updated', '{{\"type\":\"queue_updated\",\"items\":[]}}'),
         (108, 'c-under-arch', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"under-arch\"}}'),
         (109, 'c-grand', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"grand\"}}'),
         (110, 'c-orphan', 'text_delta', '{{\"type\":\"text_delta\",\"text\":\"orphan\"}}')",
        session_ev_sql("c-live-done")?,
        session_ev_sql("c-live-meta")?,
    );
    let (db, store) = open_legacy(
        "legacy-unarchived",
        &[
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, parent_id, archived, created_at, updated_at) VALUES
             ('p1', '主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 0, 10, 20),
             ('p-arch', '已归档主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 1, 10, 25),
             ('c-live-done', '旧未归档完成', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 11, 31),
             ('c-live-err', '旧未归档失败', 'codex', 'gpt-5', '/w', 'auto', 'error', 'p1', 0, 12, 32),
             ('c-live-run', '旧未归档中断', 'codex', 'gpt-5', '/w', 'ask', 'running', 'p1', 0, 13, 33),
             ('c-live-meta', '旧仅元数据活跃子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 14, 34),
             ('c-live-empty', '旧零事件活跃子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 15, 35),
             ('c-arch-empty', '旧零事件归档子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 1, 16, 36),
             ('c-under-arch', '归档主下未归档子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p-arch', 0, 17, 37),
             ('c-grand', '二级孙会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'c-live-done', 0, 18, 38),
             ('c-orphan', '孤儿子会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'missing-parent', 0, 19, 39)",
            &insert_events,
        ],
    )
    .await?;

    // 仅迁移直属旧协作：已归档（含零事件）与有真实历史的未归档子会话；空旧活跃子、孙会话、孤儿不造轮次。
    let p1_turns = store.list_collab_turns("p1", None, false).await?;
    let mut children: Vec<&str> = p1_turns.iter().map(|t| t.child_id.as_str()).collect();
    children.sort_unstable();
    assert_eq!(
        children,
        vec!["c-arch-empty", "c-live-done", "c-live-err", "c-live-run"]
    );
    for (p, pending) in [
        ("p1", true),
        ("c-live-done", false),
        ("missing-parent", false),
    ] {
        assert!(store.list_collab_turns(p, None, pending).await?.is_empty());
    }

    // 核验终态、固定截止序号（含零事件归档子固定为 0）、创建时间与已处理标记。
    for (cid, status, end_seq, created, ts) in [
        ("c-live-done", Done, Some(4), 11, 31),
        ("c-live-err", Error, Some(5), 12, 32),
        ("c-live-run", Interrupted, Some(6), 13, 33),
        ("c-arch-empty", Done, Some(0), 16, 36),
    ] {
        let t = find_turn(&p1_turns, cid)?;
        assert_eq!(
            (
                t.round,
                t.status,
                t.start_seq,
                t.end_seq,
                t.handled_at,
                t.created_at,
                t.finished_at
            ),
            (1, status, None, end_seq, Some(ts), created, Some(ts)),
            "{cid}"
        );
    }

    // 已归档顶层主会话下的有历史未归档子会话同样补快照。
    let pa = only_turn(&store, "p-arch", None).await?;
    assert_eq!(
        (
            pa.child_id.as_str(),
            pa.start_seq,
            pa.end_seq,
            pa.handled_at
        ),
        ("c-under-arch", None, Some(9), Some(37))
    );

    // 迁移绝不改动权限、归档态与派工授权配置。
    for (id, perm, archived) in [
        ("c-live-done", PermissionMode::Ask, false),
        ("c-live-err", PermissionMode::Auto, false),
        ("c-arch-empty", PermissionMode::Ask, true),
    ] {
        let s = store
            .get_session(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(id.into()))?;
        assert_eq!((s.permission, s.archived), (perm, archived));
    }
    assert_eq!(store.get_meta("delegated_models").await?, None);

    // 启动恢复仅重置会话运行态，不改动迁移快照的终态、截止序号与已处理标记。
    let _ = store.reset_busy_sessions(900).await?;
    let run_after = only_turn(&store, "p1", Some("c-live-run")).await?;
    assert_eq!(
        (run_after.status, run_after.end_seq, run_after.handled_at),
        (Interrupted, Some(6), Some(33))
    );

    // 升级后产生的新事件绝不泄漏进既有旧快照（含 end_seq=0 的空归档快照）。
    let done_snap = find_turn(&p1_turns, "c-live-done")?;
    let arch_empty = find_turn(&p1_turns, "c-arch-empty")?;
    let later_done = append_text(&store, "c-live-done", "after-upgrade").await?;
    assert!(later_done > 4);
    let done_range = store
        .list_session_events_range("c-live-done", done_snap.start_seq, done_snap.end_seq, 50)
        .await?;
    assert_eq!(seqs(&done_range), vec![2, 3, 4]);
    let _ = append_text(&store, "c-arch-empty", "after-restore").await?;
    let empty_range = store
        .list_session_events_range("c-arch-empty", arch_empty.start_seq, arch_empty.end_seq, 50)
        .await?;
    assert!(empty_range.is_empty());

    // 单独继续已迁移的旧活跃子会话：不重复造 legacy-detach 行，保留原固定截止序号。
    let detached = store
        .detach_collab_child("p1", "c-live-done", later_done, 950)
        .await?;
    assert_eq!(detached.parent_id, None);
    let _ = append_text(&store, "c-live-done", "after-detach").await?;
    let after_detach = only_turn(&store, "p1", Some("c-live-done")).await?;
    assert_eq!(
        (after_detach.end_seq, after_detach.handled_at),
        (Some(4), Some(31))
    );

    // 空旧活跃子与升级后新建子会话即便后续有了事件，重开库也绝不伪造旧快照。
    let _ = append_text(&store, "c-live-empty", "post-upgrade-chat").await?;
    let _ = append_text(&store, "c-live-meta", "post-upgrade-chat").await?;
    store
        .save_session(&session("c-new-child", Some("p1"), false))
        .await?;
    let _ = append_text(&store, "c-new-child", "new-collab-event").await?;

    drop(store);
    let reopened = SqliteStore::open(&db.0).await?;
    assert_eq!(
        reopened.list_collab_turns("p1", None, false).await?.len(),
        4
    );
    for no_snap in ["c-live-empty", "c-live-meta", "c-new-child"] {
        assert!(
            reopened
                .list_collab_turns("p1", Some(no_snap), false)
                .await?
                .is_empty(),
            "不应为 {no_snap} 生成旧快照"
        );
    }
    Ok(())
}

#[tokio::test]
async fn migration_skips_children_with_existing_turns_and_uses_subquery_indexes()
-> Result<(), StoreError> {
    // 若升级前库里已有某子会话的真实轮次，迁移绝不覆盖或重复插入快照。
    let (_db, store) = open_legacy(
        "legacy-existing-turn",
        &[
            "CREATE TABLE collab_turns (turn_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL, \
             child_id TEXT NOT NULL, round INTEGER NOT NULL, status TEXT NOT NULL, \
             start_seq INTEGER, end_seq INTEGER, error TEXT, handled_at INTEGER, \
             created_at INTEGER NOT NULL, finished_at INTEGER)",
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, parent_id, archived, created_at, updated_at) VALUES
             ('p1', '主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 0, 10, 20),
             ('c-has-turn', '已有轮次子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 11, 30),
             ('c-no-turn', '无轮次有历史子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 12, 31)",
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES
             (100, 'c-has-turn', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"real\"}'),
             (101, 'c-no-turn', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"legacy\"}')",
            "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, start_seq, end_seq, error, handled_at, created_at, finished_at) VALUES
             ('real-turn-1', 'p1', 'c-has-turn', 1, 'done', 1, 1, NULL, NULL, 100, 101)",
        ],
    )
    .await?;

    let existing = only_turn(&store, "p1", Some("c-has-turn")).await?;
    assert_eq!(
        (existing.turn_id.as_str(), existing.handled_at),
        ("real-turn-1", None)
    );

    let migrated = only_turn(&store, "p1", Some("c-no-turn")).await?;
    assert_eq!(
        (migrated.start_seq, migrated.end_seq, migrated.handled_at),
        (None, Some(2), Some(31))
    );

    // 核验迁移子查询复用既有事件与轮次索引，不扫描全表。
    assert_uses_indexes(
        &store,
        &[
            "EXPLAIN QUERY PLAN SELECT 1 FROM events e WHERE e.session_id = 'c-no-turn' \
             AND e.event_type NOT IN ('session_updated', 'queue_updated', 'hub_invalidated', \
             'collab_turn_updated', 'child_archive_failed')",
            "EXPLAIN QUERY PLAN SELECT MAX(e.seq) FROM events e WHERE e.session_id = 'c-no-turn'",
            "EXPLAIN QUERY PLAN SELECT 1 FROM collab_turns ct \
             WHERE ct.parent_id = 'p1' AND ct.child_id = 'c-no-turn'",
        ],
    )
    .await?;
    Ok(())
}
