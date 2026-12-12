//! 旧版数据库协作只读快照迁移测试（全部使用合成临时库，绝不触碰用户数据库）。

use std::path::PathBuf;

use mesh_protocol::{CollabTurn, CollabTurnStatus, PermissionMode};

use super::super::*;
use super::{append_text, seqs, session};

const LEGACY_SESSIONS_DDL: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
     model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, status TEXT NOT NULL, \
     external_id TEXT, parent_id TEXT, archived INTEGER NOT NULL, context_used INTEGER, \
     context_limit INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, \
     updated_at INTEGER NOT NULL, effort TEXT, fast INTEGER NOT NULL DEFAULT 0, \
     thinking INTEGER NOT NULL DEFAULT 0, worktree_branch TEXT, roster_row_id TEXT)";

const LEGACY_EVENTS_DDL: &str = "CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
     session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)";

async fn create_legacy_db(tag: &str, stmts: &[&str]) -> Result<PathBuf, StoreError> {
    let dir = std::env::temp_dir().join(format!("mesh-collab-{tag}-{}", uuid::Uuid::new_v4()));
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
    for sql in stmts {
        sqlx::query(sql).execute(&pool).await.map_err(query_err)?;
    }
    pool.close().await;
    Ok(dir)
}

fn find_turn<'a>(turns: &'a [CollabTurn], child_id: &str) -> Result<&'a CollabTurn, StoreError> {
    turns
        .iter()
        .find(|t| t.child_id == child_id)
        .ok_or_else(|| StoreError::NotFound(format!("缺少迁移快照: {child_id}")))
}

#[tokio::test]
async fn migrates_legacy_db_archived_children_and_uses_indexes() -> Result<(), StoreError> {
    // 构造不含 collab_turns 和 auto_continue_paused 的旧版库，并写入已归档与活跃子会话。
    let dir = create_legacy_db(
        "legacy",
        &[
            LEGACY_SESSIONS_DDL,
            LEGACY_EVENTS_DDL,
            "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, parent_id, archived, created_at, updated_at) VALUES
             ('p1', '主会话', 'codex', 'gpt-5', '/w', 'ask', 'idle', NULL, 0, 10, 20),
             ('c-old-arch', '旧归档子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 1, 11, 30),
             ('c-old-live', '旧活跃子', 'codex', 'gpt-5', '/w', 'ask', 'idle', 'p1', 0, 12, 31)",
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES
             (100, 'c-old-arch', 'text_delta', '{\"type\":\"text_delta\",\"text\":\"old\"}')",
        ],
    )
    .await?;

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

#[tokio::test]
async fn migrates_unarchived_legacy_children_with_history_and_fixes_cutoffs()
-> Result<(), StoreError> {
    let meta_session_ev = serde_json::to_string(&Event::SessionUpdated {
        session: Box::new(session("c-live-done", Some("p1"), false)),
    })
    .map_err(codec_err)?;
    let meta_only_ev = serde_json::to_string(&Event::SessionUpdated {
        session: Box::new(session("c-live-meta", Some("p1"), false)),
    })
    .map_err(codec_err)?;
    let insert_events_sql = format!(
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
        meta_session_ev.replace('\'', "''"),
        meta_only_ev.replace('\'', "''"),
    );
    let dir = create_legacy_db(
        "legacy-unarchived",
        &[
            LEGACY_SESSIONS_DDL,
            LEGACY_EVENTS_DDL,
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
            &insert_events_sql,
        ],
    )
    .await?;

    let store = SqliteStore::open(&dir).await?;

    // 仅迁移直属旧协作：已归档（含零事件）与有真实历史的未归档子会话；空旧活跃子、孙会话、孤儿不造轮次。
    let p1_turns = store.list_collab_turns("p1", None, false).await?;
    let mut migrated_children: Vec<&str> = p1_turns.iter().map(|t| t.child_id.as_str()).collect();
    migrated_children.sort_unstable();
    assert_eq!(
        migrated_children,
        vec!["c-arch-empty", "c-live-done", "c-live-err", "c-live-run"]
    );
    assert!(store.list_collab_turns("p1", None, true).await?.is_empty());
    assert!(
        store
            .list_collab_turns("c-live-done", None, false)
            .await?
            .is_empty()
    );
    assert!(
        store
            .list_collab_turns("missing-parent", None, false)
            .await?
            .is_empty()
    );

    let done_snap = find_turn(&p1_turns, "c-live-done")?;
    assert_eq!(
        (
            done_snap.round,
            done_snap.status,
            done_snap.start_seq,
            done_snap.end_seq,
            done_snap.handled_at,
            done_snap.created_at,
            done_snap.finished_at
        ),
        (
            1,
            CollabTurnStatus::Done,
            None,
            Some(4),
            Some(31),
            11,
            Some(31)
        )
    );

    let err_snap = find_turn(&p1_turns, "c-live-err")?;
    assert_eq!(
        (
            err_snap.status,
            err_snap.start_seq,
            err_snap.end_seq,
            err_snap.handled_at
        ),
        (CollabTurnStatus::Error, None, Some(5), Some(32))
    );

    let run_snap = find_turn(&p1_turns, "c-live-run")?;
    assert_eq!(
        (
            run_snap.status,
            run_snap.start_seq,
            run_snap.end_seq,
            run_snap.handled_at
        ),
        (CollabTurnStatus::Interrupted, None, Some(6), Some(33))
    );

    // 零事件已归档子会话固定截止序号 0，不留 NULL 防止恢复后泄漏后续事件。
    let arch_empty = find_turn(&p1_turns, "c-arch-empty")?;
    assert_eq!(
        (
            arch_empty.status,
            arch_empty.start_seq,
            arch_empty.end_seq,
            arch_empty.handled_at
        ),
        (CollabTurnStatus::Done, None, Some(0), Some(36))
    );

    // 已归档顶层主会话下的有历史未归档子会话同样补快照。
    let p_arch_turns = store.list_collab_turns("p-arch", None, false).await?;
    assert_eq!(p_arch_turns.len(), 1);
    assert_eq!(
        (
            p_arch_turns[0].child_id.as_str(),
            p_arch_turns[0].start_seq,
            p_arch_turns[0].end_seq,
            p_arch_turns[0].handled_at
        ),
        ("c-under-arch", None, Some(9), Some(37))
    );

    // 迁移绝不改动权限、归档态与派工授权配置。
    let live_done_session = store
        .get_session("c-live-done")
        .await?
        .ok_or_else(|| StoreError::NotFound("c-live-done".into()))?;
    assert_eq!(live_done_session.permission, PermissionMode::Ask);
    assert!(!live_done_session.archived);
    let live_err_session = store
        .get_session("c-live-err")
        .await?
        .ok_or_else(|| StoreError::NotFound("c-live-err".into()))?;
    assert_eq!(live_err_session.permission, PermissionMode::Auto);
    assert!(!live_err_session.archived);
    let arch_empty_session = store
        .get_session("c-arch-empty")
        .await?
        .ok_or_else(|| StoreError::NotFound("c-arch-empty".into()))?;
    assert!(arch_empty_session.archived);
    assert_eq!(store.get_meta("delegated_models").await?, None);

    // 启动恢复仅重置会话运行态，不改动迁移快照的终态、截止序号与已处理标记。
    let _ = store.reset_busy_sessions(900).await?;
    let run_after_reset = store
        .list_collab_turns("p1", Some("c-live-run"), false)
        .await?;
    assert_eq!(run_after_reset.len(), 1);
    assert_eq!(
        (
            run_after_reset[0].status,
            run_after_reset[0].end_seq,
            run_after_reset[0].handled_at
        ),
        (CollabTurnStatus::Interrupted, Some(6), Some(33))
    );

    // 升级后产生的新事件绝不泄漏进既有旧快照（含 end_seq=0 的空归档快照）。
    let later_done = append_text(&store, "c-live-done", "after-upgrade").await?;
    assert!(later_done > 4);
    let done_range = store
        .list_session_events_range("c-live-done", done_snap.start_seq, done_snap.end_seq, 50)
        .await?;
    assert_eq!(seqs(&done_range), vec![2, 3, 4]);

    let _later_arch = append_text(&store, "c-arch-empty", "after-restore").await?;
    let empty_range = store
        .list_session_events_range("c-arch-empty", arch_empty.start_seq, arch_empty.end_seq, 50)
        .await?;
    assert!(empty_range.is_empty());

    // 单独继续已迁移的旧活跃子会话：不重复造 legacy-detach 行，保留原固定截止序号。
    let detached = store
        .detach_collab_child("p1", "c-live-done", later_done, 950)
        .await?;
    assert_eq!(detached.parent_id, None);
    let _post_detach = append_text(&store, "c-live-done", "after-detach").await?;
    let turns_after_detach = store
        .list_collab_turns("p1", Some("c-live-done"), false)
        .await?;
    assert_eq!(turns_after_detach.len(), 1);
    assert_eq!(turns_after_detach[0].end_seq, Some(4));
    assert_eq!(turns_after_detach[0].handled_at, Some(31));

    // 空旧活跃子与升级后新建子会话即便后续有了事件，重开库也绝不伪造旧快照。
    let _ = append_text(&store, "c-live-empty", "post-upgrade-chat").await?;
    let _ = append_text(&store, "c-live-meta", "post-upgrade-chat").await?;
    store
        .save_session(&session("c-new-child", Some("p1"), false))
        .await?;
    let _ = append_text(&store, "c-new-child", "new-collab-event").await?;

    drop(store);
    let reopened = SqliteStore::open(&dir).await?;
    let reopened_turns = reopened.list_collab_turns("p1", None, false).await?;
    assert_eq!(reopened_turns.len(), 4);
    for no_snap in ["c-live-empty", "c-live-meta", "c-new-child"] {
        assert!(
            reopened
                .list_collab_turns("p1", Some(no_snap), false)
                .await?
                .is_empty(),
            "不应为 {no_snap} 生成旧快照"
        );
    }

    drop(reopened);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn migration_skips_children_with_existing_turns_and_uses_subquery_indexes()
-> Result<(), StoreError> {
    // 若升级前库里已有某子会话的真实轮次，迁移绝不覆盖或重复插入快照。
    let dir = create_legacy_db(
        "legacy-existing-turn",
        &[
            LEGACY_SESSIONS_DDL,
            LEGACY_EVENTS_DDL,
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

    let store = SqliteStore::open(&dir).await?;
    let existing = store
        .list_collab_turns("p1", Some("c-has-turn"), false)
        .await?;
    assert_eq!(existing.len(), 1);
    assert_eq!(existing[0].turn_id, "real-turn-1");
    assert_eq!(existing[0].handled_at, None);

    let migrated = store
        .list_collab_turns("p1", Some("c-no-turn"), false)
        .await?;
    assert_eq!(migrated.len(), 1);
    assert_eq!(migrated[0].start_seq, None);
    assert_eq!(migrated[0].end_seq, Some(2));
    assert_eq!(migrated[0].handled_at, Some(31));

    // 核验迁移子查询复用既有事件与轮次索引，不扫描全表。
    for query in [
        "EXPLAIN QUERY PLAN SELECT 1 FROM events e WHERE e.session_id = 'c-no-turn' \
         AND e.event_type NOT IN ('session_updated', 'queue_updated', 'hub_invalidated', \
         'collab_turn_updated', 'child_archive_failed')",
        "EXPLAIN QUERY PLAN SELECT MAX(e.seq) FROM events e WHERE e.session_id = 'c-no-turn'",
        "EXPLAIN QUERY PLAN SELECT 1 FROM collab_turns ct \
         WHERE ct.parent_id = 'p1' AND ct.child_id = 'c-no-turn'",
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

    drop(store);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
