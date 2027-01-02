use std::path::Path;

use mesh_protocol::{CollabTurnStatus, Event, ExternalMcpServer, LinkInfo};
use sqlx::sqlite::SqliteJournalMode;

use super::codec::{SCHEMA, SCHEMA_VERSION, init_schema_with};
use super::test_support::{TempDir, sample_session, sample_turn, user_version};
use super::*;
use crate::storage::StoredLink;

async fn seed_raw_db(dir: &Path, wal: bool, stmts: &[&str]) -> Result<Vec<u8>, StoreError> {
    let db_path = dir.join("mesh.db");
    let mut opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
    if wal {
        opts = opts.journal_mode(SqliteJournalMode::Wal);
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    for sql in stmts {
        sqlx::query(sql).execute(&pool).await.map_err(query_err)?;
    }
    pool.close().await;
    std::fs::read(&db_path).map_err(|e| StoreError::Query(e.to_string()))
}

async fn assert_rejected_untouched(
    dir: &Path,
    tag: &str,
    before: &[u8],
    expect_dir_hint: bool,
) -> Result<StoreError, StoreError> {
    let err = match SqliteStore::open(dir).await {
        Ok(_) => return Err(StoreError::Init(format!("{tag} 不应成功打开"))),
        Err(err) => err,
    };
    assert!(
        matches!(err, StoreError::Init(_)),
        "{tag} 应返回 StoreError::Init: {err}"
    );
    if expect_dir_hint {
        assert!(
            matches!(err, StoreError::Init(ref msg) if msg.contains("目录")),
            "{tag} 报错应明确提示换目录: {err}"
        );
    }
    let after = std::fs::read(dir.join("mesh.db")).map_err(|e| StoreError::Query(e.to_string()))?;
    assert_eq!(before, after.as_slice(), "{tag} 拒绝后不得改写数据库文件");
    assert!(!dir.join("mesh.db-wal").exists(), "{tag} 不应残留 -wal");
    assert!(!dir.join("mesh.db-shm").exists(), "{tag} 不应残留 -shm");
    Ok(err)
}

#[tokio::test]
async fn fresh_db_initializes_v4_atomically_and_reopens_same_generation() -> Result<(), StoreError>
{
    let mem = SqliteStore::open_in_memory().await?;
    assert_eq!(user_version(&mem.pool).await?, SCHEMA_VERSION);

    let zero_dir = TempDir::new("zero-byte")?;
    std::fs::write(zero_dir.0.join("mesh.db"), []).map_err(|e| StoreError::Init(e.to_string()))?;
    let zero_store = SqliteStore::open(&zero_dir.0).await?;
    assert_eq!(user_version(&zero_store.pool).await?, SCHEMA_VERSION);
    drop(zero_store);

    let atomic_dir = TempDir::new("atomic-rollback")?;
    let atomic_db = atomic_dir.0.join("mesh.db");
    let raw_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&atomic_db)
                .create_if_missing(true),
        )
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    let bad_stmts = [SCHEMA[0], "CREATE TABLE broken (syntax error"];
    let mut raw_conn = raw_pool
        .acquire()
        .await
        .map_err(|e| StoreError::Init(e.to_string()))?;
    assert!(matches!(
        init_schema_with(&mut raw_conn, &bad_stmts).await,
        Err(StoreError::Init(_))
    ));
    drop(raw_conn);
    let objs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&raw_pool)
        .await
        .map_err(query_err)?;
    assert_eq!((objs, user_version(&raw_pool).await?), (0, 0));
    raw_pool.close().await;
    let recovered = SqliteStore::open(&atomic_dir.0).await?;
    assert_eq!(user_version(&recovered.pool).await?, SCHEMA_VERSION);
    drop(recovered);

    // 全新目录建表、写入全套同代数据、关闭后重开完整恢复，且不生成旧表与旧迁移键。
    let dir = TempDir::new("fresh-init")?;
    let store = SqliteStore::open(&dir.0).await?;
    let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    assert!(
        journal.eq_ignore_ascii_case("wal"),
        "expected wal journal_mode, got {journal:?}"
    );
    let grants: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'workspace_file_grants'",
    )
    .fetch_one(&store.pool)
    .await
    .map_err(query_err)?;
    assert_eq!(grants, 0);
    for key in [
        "telemetry_normalized_through_seq",
        "collab_legacy_archived_migrated",
    ] {
        assert_eq!(store.get_meta(key).await?, None);
    }

    store.set_meta("node_id", "hub-v4").await?;
    store
        .save_session(&sample_session("p1", "同代主会话", "/work", 50, false))
        .await?;
    let mut child = sample_session("c1", "同代子会话", "/work", 55, false);
    child.parent_id = Some("p1".into());
    store.save_session(&child).await?;
    assert!(store.set_auto_continue_paused("p1", true).await?);
    let ev = store
        .append_event(
            Some("c1"),
            Event::TextDelta {
                text: "v4-body".into(),
            },
        )
        .await?;
    let mut turn = sample_turn("t-v4", "p1", "c1", 1, CollabTurnStatus::Done);
    turn.start_seq = Some(ev.seq);
    turn.end_seq = Some(ev.seq);
    turn.created_at = 100;
    turn.finished_at = Some(120);
    store.upsert_collab_turn(&turn).await?;
    store
        .save_link(&StoredLink {
            info: LinkInfo {
                id: "link-v4".into(),
                name: "Mac".into(),
                last_seen_at: 20,
            },
            token_hash: "hash-v4".into(),
            paired_at: 10,
        })
        .await?;
    store
        .save_external_mcp(
            &ExternalMcpServer {
                name: "docs".into(),
                command: "npx".into(),
                args: vec!["docs-mcp".into()],
                env: Vec::new(),
            },
            None,
        )
        .await?;
    drop(store);

    let reopened = SqliteStore::open(&dir.0).await?;
    assert_eq!(user_version(&reopened.pool).await?, SCHEMA_VERSION);
    assert_eq!(
        reopened.get_meta("node_id").await?.as_deref(),
        Some("hub-v4")
    );
    assert!(reopened.is_auto_continue_paused("p1").await?);
    assert_eq!(reopened.list_child_sessions("p1", true).await?.len(), 1);
    assert_eq!(reopened.list_collab_turns("p1", None, true).await?.len(), 1);
    assert_eq!(reopened.list_links().await?.len(), 1);
    assert_eq!(reopened.list_external_mcps().await?.len(), 1);
    assert_eq!(reopened.latest_seq().await?, ev.seq);
    assert_eq!(
        reopened
            .list_session_events_range("c1", Some(ev.seq), Some(ev.seq), 10)
            .await?
            .len(),
        1
    );

    // 核验关键索引在同代库生效，不退化为全表扫描。
    for explain in [
        "EXPLAIN QUERY PLAN SELECT seq, ts, session_id, payload_json FROM events \
         WHERE session_id = 'c1' AND seq >= 1 AND seq <= 10 ORDER BY seq ASC LIMIT 10",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
         WHERE parent_id = 'p1' ORDER BY created_at ASC, round ASC, turn_id ASC",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
         WHERE parent_id = 'p1' AND child_id = 'c1' ORDER BY created_at ASC, round ASC, turn_id ASC",
        "EXPLAIN QUERY PLAN SELECT id FROM sessions WHERE parent_id = 'p1'",
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns WHERE status = 'running'",
    ] {
        let plans: Vec<(i64, i64, i64, String)> = sqlx::query_as(explain)
            .fetch_all(&reopened.pool)
            .await
            .map_err(query_err)?;
        let summary = plans
            .into_iter()
            .map(|r| r.3)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            summary.contains("USING INDEX") || summary.contains("USING COVERING INDEX"),
            "{explain} -> {summary}"
        );
        assert!(
            !summary.contains("SCAN "),
            "全表扫描: {explain} -> {summary}"
        );
    }

    // 核验外置附件部分索引与 collab_turns 主键直查生效。
    let blob_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT payload_json FROM events \
         WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
           AND instr(payload_json, 'mesh-blob:sha256:') > 0",
    )
    .fetch_all(&reopened.pool)
    .await
    .map_err(query_err)?;
    let blob_summary = blob_plan
        .into_iter()
        .map(|r| r.3)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        blob_summary.contains("USING INDEX idx_events_blob_refs"),
        "附件引用查询未命中部分索引: {blob_summary}"
    );

    let pk_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT turn_id FROM collab_turns \
         WHERE turn_id = 't-v4' AND parent_id = 'p1' AND child_id = 'c1'",
    )
    .fetch_all(&reopened.pool)
    .await
    .map_err(query_err)?;
    let pk_summary = pk_plan
        .into_iter()
        .map(|r| r.3)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        pk_summary.contains("SEARCH collab_turns USING INDEX")
            && !pk_summary.contains("USE TEMP B-TREE"),
        "按 turn_id 直查应命中主键且无排序开销: {pk_summary}"
    );

    // 核验多 event_type 覆盖索引 UNION ALL 分支全部命中 idx_events_session_type_seq 且外层按主键回表。
    let multi_type_sql = format!(
        "EXPLAIN QUERY PLAN {}",
        super::pages::build_covering_union_sql(3, "DESC")
    );
    let multi_plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&multi_type_sql)
        .bind("c1")
        .bind(0i64)
        .bind(100i64)
        .bind(20i64)
        .bind("text_delta")
        .bind("stream_rollback")
        .bind("turn_finished")
        .fetch_all(&reopened.pool)
        .await
        .map_err(query_err)?;
    let multi_summary = multi_plan
        .into_iter()
        .map(|r| r.3)
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        multi_summary.contains("USING INTEGER PRIMARY KEY")
            && multi_summary.contains("COVERING INDEX idx_events_session_type_seq"),
        "多 event_type 分页应走覆盖索引 UNION ALL + 主键回表: {multi_summary}"
    );
    Ok(())
}

#[tokio::test]
async fn rejects_unversioned_legacy_and_unknown_version_dbs_without_modification()
-> Result<(), StoreError> {
    // 1. 非空无版本旧库（旧列 rollback、WAL、workspace_file_grants、含同名全表但 user_version=0）均拒绝且逐字节不改写。
    for (tag, wal, stmts) in [
        (
            "legacy-rollback",
            false,
            vec![
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, worktree_branch TEXT, roster_json TEXT)",
                "INSERT INTO sessions VALUES ('legacy-1', '旧库', 'mesh/wt', '{bad')",
            ],
        ),
        (
            "legacy-wal",
            true,
            vec![
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL)",
                "INSERT INTO sessions VALUES ('legacy-wal-1', '旧WAL库')",
            ],
        ),
        (
            "legacy-grants",
            false,
            vec![
                "CREATE TABLE workspace_file_grants (session_id TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY (session_id, path))",
                "INSERT INTO workspace_file_grants VALUES ('s1', '/tmp/fixture.txt')",
            ],
        ),
        ("unversioned-full-schema", false, SCHEMA.to_vec()),
    ] {
        let dir = TempDir::new(tag)?;
        let before = seed_raw_db(&dir.0, wal, &stmts).await?;
        assert_rejected_untouched(&dir.0, tag, &before, true).await?;
    }

    // 2. 未知 user_version（1 / 3 / 5 / -1）与残缺 v4 库必须明确拒绝且逐字节不改写。
    for (tag, stmts) in [
        ("ver-1", vec!["PRAGMA user_version = 1"]),
        (
            "ver-3",
            vec![
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                "PRAGMA user_version = 3",
            ],
        ),
        ("ver-5", vec!["PRAGMA user_version = 5"]),
        ("ver-neg", vec!["PRAGMA user_version = -1"]),
        ("ver-4-incomplete", vec!["PRAGMA user_version = 4"]),
    ] {
        let dir = TempDir::new(tag)?;
        let before = seed_raw_db(&dir.0, false, &stmts).await?;
        assert_rejected_untouched(&dir.0, tag, &before, true).await?;
    }

    // 3. 非 SQLite 损坏文件同样拒绝且不覆盖原文件。
    let corrupt_dir = TempDir::new("not-sqlite")?;
    let payload = b"not-a-sqlite-database-file";
    std::fs::write(corrupt_dir.0.join("mesh.db"), payload)
        .map_err(|e| StoreError::Init(e.to_string()))?;
    assert_rejected_untouched(&corrupt_dir.0, "not-sqlite", payload, false).await?;
    Ok(())
}

#[tokio::test]
async fn rejects_v4_db_missing_required_columns_without_modification() -> Result<(), StoreError> {
    let dir = TempDir::new("v4-missing-col")?;
    let sessions_ddl = SCHEMA
        .iter()
        .find(|s| s.starts_with("CREATE TABLE sessions "))
        .ok_or_else(|| StoreError::Init("缺少 sessions DDL".into()))?
        .replace(", auto_continue_paused INTEGER NOT NULL DEFAULT 0", "");
    let mut stmts: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE sessions ") {
                sessions_ddl.as_str()
            } else {
                *s
            }
        })
        .collect();
    stmts.push("PRAGMA user_version = 4");
    let before = seed_raw_db(&dir.0, false, &stmts).await?;
    let err = assert_rejected_untouched(&dir.0, "v4-missing-col", &before, true).await?;
    assert!(
        matches!(&err, StoreError::Init(msg) if msg.contains("auto_continue_paused")),
        "缺列报错应明确指出列名: {err}"
    );
    Ok(())
}
