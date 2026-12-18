use std::path::{Path, PathBuf};

use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, ExternalMcpServer, LinkInfo};
use sqlx::sqlite::SqliteJournalMode;

use super::codec::{SCHEMA, SCHEMA_VERSION, codec_err, init_schema_with};
use super::tests::sample_session;
use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, StoreError> {
        let dir = std::env::temp_dir().join(format!("mesh-v4-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| StoreError::Init(e.to_string()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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
) -> Result<(), StoreError> {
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
    Ok(())
}

#[tokio::test]
async fn fresh_db_initializes_v4_atomically_and_reopens_same_generation() -> Result<(), StoreError>
{
    let mem = SqliteStore::open_in_memory().await?;
    let mem_ver: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mem.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(mem_ver, SCHEMA_VERSION);

    // 预存在 0 字节空文件也视作空库，原子初始化为 v4 并启用 WAL。
    let zero_dir = TempDir::new("zero-byte")?;
    std::fs::write(zero_dir.0.join("mesh.db"), []).map_err(|e| StoreError::Init(e.to_string()))?;
    let zero_store = SqliteStore::open(&zero_dir.0).await?;
    let zero_ver: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&zero_store.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(zero_ver, SCHEMA_VERSION);
    drop(zero_store);

    // 单事务原子性：建表中途失败时已建表与 user_version 一并回滚，随后仍可正常建库。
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
    let ver_after_fail: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&raw_pool)
        .await
        .map_err(query_err)?;
    assert_eq!((objs, ver_after_fail), (0, 0));
    raw_pool.close().await;
    let recovered = SqliteStore::open(&atomic_dir.0).await?;
    let ver_recovered: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&recovered.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(ver_recovered, SCHEMA_VERSION);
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
    store
        .upsert_collab_turn(&CollabTurn {
            turn_id: "t-v4".into(),
            parent_id: "p1".into(),
            child_id: "c1".into(),
            round: 1,
            status: CollabTurnStatus::Done,
            start_seq: Some(ev.seq),
            end_seq: Some(ev.seq),
            summary: None,
            error: None,
            handled_at: None,
            created_at: 100,
            finished_at: Some(120),
        })
        .await?;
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
        .save_external_mcp(&ExternalMcpServer {
            name: "docs".into(),
            command: "npx".into(),
            args: vec!["docs-mcp".into()],
            env: Vec::new(),
        })
        .await?;
    drop(store);

    let reopened = SqliteStore::open(&dir.0).await?;
    let reopened_ver: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&reopened.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(reopened_ver, SCHEMA_VERSION);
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
async fn opening_existing_v4_db_cleans_dead_index_and_legacy_links_level_without_data_loss()
-> Result<(), StoreError> {
    let dir = TempDir::new("legacy-v4-compat")?;
    let mut legacy_stmts: Vec<&str> = SCHEMA.to_vec();
    // 模拟旧版 v4 库中的 `links.level TEXT NOT NULL` 与死索引 `idx_events_type_ts`。
    legacy_stmts.retain(|s| !s.starts_with("CREATE TABLE links "));
    legacy_stmts.push(
        "CREATE TABLE links (\
            id TEXT PRIMARY KEY, name TEXT NOT NULL, level TEXT NOT NULL, \
            token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
            last_seen_at INTEGER NOT NULL)",
    );
    legacy_stmts.push("CREATE INDEX idx_events_type_ts ON events(event_type, ts)");
    legacy_stmts.push("PRAGMA user_version = 4");
    legacy_stmts.push(
        "INSERT INTO links (id, name, level, token_hash, paired_at, last_seen_at) \
         VALUES ('old-link', '旧设备', 'admin', 'old-hash', 100, 200)",
    );
    legacy_stmts.push(
        "INSERT INTO events (ts, session_id, event_type, payload_json) \
         VALUES (100, 's1', 'session_cleared', '{\"type\":\"session_cleared\"}')",
    );
    let _ = seed_raw_db(&dir.0, false, &legacy_stmts).await?;

    let store = SqliteStore::open(&dir.0).await?;
    let ver: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&store.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(ver, SCHEMA_VERSION);

    let dead_idx: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_events_type_ts'",
    )
    .fetch_one(&store.pool)
    .await
    .map_err(query_err)?;
    assert_eq!(
        dead_idx, 0,
        "打开存量 v4 库必须安全移除死索引 idx_events_type_ts"
    );

    let link_cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(links)")
            .fetch_all(&store.pool)
            .await
            .map_err(query_err)?;
    assert!(
        !link_cols.iter().any(|c| c.1 == "level"),
        "打开存量 v4 库必须清理废弃列 links.level，避免后续插入失败"
    );

    // 存量已配对设备保留完整，且可继续配对新设备；历史 session_cleared 行读取时优雅跳过。
    assert_eq!(
        store.get_link("old-link").await?.map(|l| l.name),
        Some("旧设备".into())
    );
    store
        .save_link(&StoredLink {
            info: LinkInfo {
                id: "new-link".into(),
                name: "新设备".into(),
                last_seen_at: 300,
            },
            token_hash: "new-hash".into(),
            paired_at: 300,
        })
        .await?;
    assert_eq!(store.list_links().await?.len(), 2);
    assert!(
        store
            .list_session_events_before("s1", None, 10)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn rejects_v4_db_missing_required_columns_without_modification() -> Result<(), StoreError> {
    let dir = TempDir::new("v4-missing-col")?;
    let missing_col_sessions = "CREATE TABLE sessions (\
        id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
        model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
        status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
        archived INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, pinned_at INTEGER, context_used INTEGER, \
        context_limit INTEGER NOT NULL DEFAULT 0, \
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
        effort TEXT, fast INTEGER NOT NULL DEFAULT 0, thinking INTEGER NOT NULL DEFAULT 0, \
        context_tier TEXT, agent_profiles_json TEXT)";
    let mut stmts: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE sessions ") {
                missing_col_sessions
            } else {
                *s
            }
        })
        .collect();
    stmts.push("PRAGMA user_version = 4");
    let before = seed_raw_db(&dir.0, false, &stmts).await?;
    let err = match SqliteStore::open(&dir.0).await {
        Ok(_) => return Err(StoreError::Init("缺列 v4 库不应成功打开".into())),
        Err(err) => err,
    };
    assert!(
        matches!(&err, StoreError::Init(msg) if msg.contains("auto_continue_paused") && msg.contains("目录")),
        "缺列报错应明确指出表与列名并提示目录: {err}"
    );
    let after =
        std::fs::read(dir.0.join("mesh.db")).map_err(|e| StoreError::Query(e.to_string()))?;
    assert_eq!(before, after, "缺列拒绝后不得改写数据库文件");
    Ok(())
}

#[tokio::test]
async fn cleans_legacy_cursor_sessions_events_collab_and_meta_idempotently()
-> Result<(), StoreError> {
    let dir = TempDir::new("v4-cursor-cleanup")?;
    let mut stmts: Vec<&str> = SCHEMA.to_vec();
    stmts.extend([
        "PRAGMA user_version = 4",
        // Cursor 主会话与其子会话（非 Cursor）、非 Cursor 主会话与其 Cursor 子会话、以及纯 Codex/Claude/Agy 会话。
        "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, archived, created_at, updated_at, agent_profiles_json) VALUES \
         ('cur-root', '旧 Cursor', 'cursor', 'grok-4.7', '/p', 'auto', 'idle', 0, 1, 10, NULL), \
         ('cur-desc', 'Cursor 子孙', 'codex', 'gpt-5.4', '/p', 'auto', 'idle', 0, 2, 11, NULL), \
         ('codex-keep', 'Codex 主', 'codex', 'gpt-5.4', '/p', 'auto', 'idle', 0, 3, 12, '[{\"provider\":\"cursor\",\"model\":\"grok-4.7\"},{\"provider\":\"claude\",\"model\":\"sonnet\"}]'), \
         ('cur-child', 'Cursor 子', 'cursor', 'composer-2.5', '/p', 'auto', 'idle', 0, 4, 13, NULL), \
         ('claude-keep', 'Claude 单', 'claude', 'sonnet', '/p', 'auto', 'idle', 0, 5, 14, '[{\"provider\":\"cursor\",\"model\":\"grok-4.7\"}]'), \
         ('agy-keep', 'Agy 单', 'agy', 'gemini-4-neon', '/p', 'auto', 'idle', 0, 6, 15, NULL)",
        "UPDATE sessions SET parent_id = 'cur-root' WHERE id = 'cur-desc'",
        "UPDATE sessions SET parent_id = 'codex-keep' WHERE id = 'cur-child'",
        "INSERT INTO collab_turns (turn_id, parent_id, child_id, round, status, created_at) VALUES \
         ('t-cur-root', 'cur-root', 'cur-desc', 1, 'done', 1), \
         ('t-cur-child', 'codex-keep', 'cur-child', 1, 'done', 2), \
         ('t-keep', 'codex-keep', 'claude-keep', 1, 'done', 3)",
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES \
         (1, 'cur-root', 'user_message', '{\"type\":\"user_message\",\"text\":\"drop\",\"images\":[]}'), \
         (2, 'cur-desc', 'user_message', '{\"type\":\"user_message\",\"text\":\"drop-desc\",\"images\":[]}'), \
         (3, 'cur-child', 'user_message', '{\"type\":\"user_message\",\"text\":\"drop-child\",\"images\":[]}'), \
         (4, 'codex-keep', 'user_message', '{\"type\":\"user_message\",\"text\":\"keep\",\"images\":[]}'), \
         (5, 'codex-keep', 'agent_switched', '{\"type\":\"agent_switched\",\"to_provider\":\"cursor\",\"to_model\":\"grok-4.7\"}'), \
         (6, 'codex-keep', 'turn_finished', '{\"type\":\"turn_finished\",\"turn_id\":\"t1\",\"ok\":true,\"error\":null,\"provider\":\"cursor\"}'), \
         (7, 'claude-keep', 'session_updated', '{\"type\":\"session_updated\",\"session\":{\"id\":\"claude-keep\",\"title\":\"Claude 单\",\"provider\":\"claude\",\"model\":\"sonnet\",\"agent_models\":{\"cursor\":{\"model\":\"grok-4.7\"},\"claude\":{\"model\":\"sonnet\"}},\"cwd\":\"/p\",\"permission\":\"auto\",\"status\":\"idle\",\"external_id\":null,\"parent_id\":null,\"archived\":false,\"context_used\":null,\"context_limit\":0,\"created_at\":5,\"updated_at\":14}}'), \
         (8, 'agy-keep', 'user_message', '{\"type\":\"user_message\",\"text\":\"keep-agy\",\"images\":[]}')",
        "INSERT INTO meta (key, value) VALUES \
         ('enabled_models', '{\"cursor\":[\"grok-4.7\"],\"codex\":[\"gpt-5.4\"]}'), \
         ('delegated_models', '{\"cursor\":[\"grok-4.7\"],\"claude\":[\"sonnet\"]}'), \
         ('hub_auto_compact', '{\"cursor\":\"85%\",\"codex\":\"900K\"}'), \
         ('model_prefs', '{\"last_provider\":\"cursor\",\"by_provider\":{\"cursor\":{\"model\":\"grok-4.7\"},\"agy\":{\"model\":\"gemini-4-neon\"}}}')",
    ]);
    let _ = seed_raw_db(&dir.0, false, &stmts).await?;

    let store = SqliteStore::open(&dir.0).await?;
    let mut ids: Vec<String> = store
        .list_sessions(true, None)
        .await?
        .into_iter()
        .map(|s| s.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["agy-keep", "claude-keep", "codex-keep"]);

    let codex_profiles = store.get_agent_profiles("codex-keep").await?;
    assert_eq!(codex_profiles.len(), 1);
    assert_eq!(
        codex_profiles[0].provider,
        mesh_protocol::ProviderKind::Claude
    );
    assert!(store.get_agent_profiles("claude-keep").await?.is_empty());

    let codex_events = store
        .list_session_events_before("codex-keep", None, 20)
        .await?;
    assert_eq!(codex_events.len(), 2);
    assert!(codex_events.iter().any(|e| matches!(
        &e.event,
        mesh_protocol::Event::TurnFinished { provider: None, .. }
    )));
    let claude_events = store
        .list_session_events_before("claude-keep", None, 20)
        .await?;
    assert_eq!(claude_events.len(), 1);
    assert!(matches!(
        &claude_events[0].event,
        mesh_protocol::Event::SessionUpdated { session }
            if session.agent_models.len() == 1
                && session.agent_models.contains_key(&mesh_protocol::ProviderKind::Claude)
    ));
    let agy_events = store
        .list_session_events_before("agy-keep", None, 20)
        .await?;
    assert_eq!(agy_events.len(), 1);

    let turns: Vec<String> =
        sqlx::query_scalar("SELECT turn_id FROM collab_turns ORDER BY turn_id")
            .fetch_all(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!(turns, vec!["t-keep"]);
    let raw_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM events WHERE session_id IN ('cur-root', 'cur-desc', 'cur-child')",
    )
    .fetch_one(&store.pool)
    .await
    .map_err(query_err)?;
    assert_eq!(raw_events, 0);

    assert_eq!(
        store.get_meta("enabled_models").await?.as_deref(),
        Some(r#"{"codex":["gpt-5.4"]}"#)
    );
    assert_eq!(
        store.get_meta("delegated_models").await?.as_deref(),
        Some(r#"{"claude":["sonnet"]}"#)
    );
    assert_eq!(
        store.get_meta("hub_auto_compact").await?.as_deref(),
        Some(r#"{"codex":"900K"}"#)
    );
    let prefs: serde_json::Value = serde_json::from_str(
        store
            .get_meta("model_prefs")
            .await?
            .as_deref()
            .unwrap_or("{}"),
    )
    .map_err(codec_err)?;
    assert!(prefs.get("last_provider").is_none());
    assert!(prefs["by_provider"].get("cursor").is_none());
    assert_eq!(prefs["by_provider"]["agy"]["model"], "gemini-4-neon");
    drop(store);

    // 二次打开保持幂等且不报错。
    let reopened = SqliteStore::open(&dir.0).await?;
    assert_eq!(reopened.list_sessions(true, None).await?.len(), 3);
    Ok(())
}
