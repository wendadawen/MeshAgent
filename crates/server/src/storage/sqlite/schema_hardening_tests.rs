//! SQLite Schema 约束校验、索引自愈、实例锁、只读保护与诊断单测。

use std::path::Path;

use mesh_protocol::{Event, ModelPref, ProviderKind};

use super::codec::SCHEMA;
use super::test_support::{TempDir, sample_session};
use super::*;
use crate::storage::AgentProfile;

async fn seed_raw_db(dir: &Path, stmts: &[&str]) -> Result<Vec<u8>, StoreError> {
    let db_path = dir.join("mesh.db");
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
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
) -> Result<StoreError, StoreError> {
    let err = match SqliteStore::open(dir).await {
        Ok(_) => return Err(StoreError::Init(format!("{tag} 不应成功打开"))),
        Err(err) => err,
    };
    let after = std::fs::read(dir.join("mesh.db")).map_err(|e| StoreError::Query(e.to_string()))?;
    assert_eq!(before, after.as_slice(), "{tag} 拒绝后不得改写数据库文件");
    assert!(!dir.join("mesh.db-wal").exists(), "{tag} 不应残留 -wal");
    assert!(!dir.join("mesh.db-shm").exists(), "{tag} 不应残留 -shm");
    Ok(err)
}

#[tokio::test]
async fn rejects_v4_db_missing_pk_autoincrement_or_links_unique() -> Result<(), StoreError> {
    let dir_auto = TempDir::new("v4-no-autoinc")?;
    let events_no_auto = SCHEMA
        .iter()
        .find(|s| s.starts_with("CREATE TABLE events "))
        .ok_or_else(|| StoreError::Init("缺少 events DDL".into()))?
        .replace("INTEGER PRIMARY KEY AUTOINCREMENT", "INTEGER PRIMARY KEY");
    let mut stmts: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE events ") {
                events_no_auto.as_str()
            } else {
                *s
            }
        })
        .collect();
    stmts.push("PRAGMA user_version = 4");
    let before = seed_raw_db(&dir_auto.0, &stmts).await?;
    let err = assert_rejected_untouched(&dir_auto.0, "v4-no-autoinc", &before).await?;
    assert!(err.to_string().contains("AUTOINCREMENT"), "{err}");

    let dir_pk = TempDir::new("v4-no-pk")?;
    let meta_no_pk = "CREATE TABLE meta (key TEXT, value TEXT NOT NULL)";
    let mut stmts_pk: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE meta ") {
                meta_no_pk
            } else {
                *s
            }
        })
        .collect();
    stmts_pk.push("PRAGMA user_version = 4");
    let before_pk = seed_raw_db(&dir_pk.0, &stmts_pk).await?;
    let err_pk = assert_rejected_untouched(&dir_pk.0, "v4-no-pk", &before_pk).await?;
    assert!(err_pk.to_string().contains("PRIMARY KEY"), "{err_pk}");

    let dir_uniq = TempDir::new("v4-no-link-uniq")?;
    let links_no_uniq = "CREATE TABLE links (id TEXT PRIMARY KEY, name TEXT NOT NULL, token_hash TEXT NOT NULL, paired_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL)";
    let mut stmts_uniq: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE links ") {
                links_no_uniq
            } else {
                *s
            }
        })
        .collect();
    stmts_uniq.push("PRAGMA user_version = 4");
    let before_uniq = seed_raw_db(&dir_uniq.0, &stmts_uniq).await?;
    let err_uniq = assert_rejected_untouched(&dir_uniq.0, "v4-no-link-uniq", &before_uniq).await?;
    assert!(err_uniq.to_string().contains("UNIQUE"), "{err_uniq}");
    Ok(())
}

#[tokio::test]
async fn ensure_indexes_recreates_all_missing_core_indexes_on_v4_db() -> Result<(), StoreError> {
    let dir = TempDir::new("v4-missing-indexes")?;
    let store = SqliteStore::open(&dir.0).await?;
    let indexes = [
        "idx_sessions_parent_id",
        "idx_collab_turns_parent",
        "idx_collab_turns_parent_child",
        "idx_collab_turns_running",
        "idx_events_session_seq",
        "idx_events_session_type_seq",
        "idx_events_blob_refs",
    ];
    for idx in indexes {
        sqlx::query(&format!("DROP INDEX {idx}"))
            .execute(&store.pool)
            .await
            .map_err(query_err)?;
    }
    drop(store);

    let reopened = SqliteStore::open(&dir.0).await?;
    let existing: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'index'")
            .fetch_all(&reopened.pool)
            .await
            .map_err(query_err)?;
    for idx in indexes {
        assert!(
            existing.iter().any(|name| name == idx),
            "重开后应补建索引 {idx}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn open_acquires_exclusive_db_lock_and_rejects_concurrent_second_open()
-> Result<(), StoreError> {
    let dir = TempDir::new("db-lock-exclusive")?;
    let first = SqliteStore::open(&dir.0).await?;
    let err = match SqliteStore::open(&dir.0).await {
        Ok(_) => return Err(StoreError::Init("并发双开同一目录必须被拒绝".into())),
        Err(err) => err,
    };
    assert!(
        matches!(err, StoreError::Init(ref msg) if msg.contains("占用")),
        "并发双开报错应提示占用: {err}"
    );
    drop(first);
    let reopened = SqliteStore::open(&dir.0).await?;
    drop(reopened);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn open_rejects_symlink_attachments_and_preserves_readonly_non_wal_db()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let sym_dir = TempDir::new("att-dir-symlink")?;
    let target = sym_dir.0.join("outside-att");
    std::fs::create_dir(&target)?;
    symlink(&target, sym_dir.0.join("attachments"))?;
    assert!(SqliteStore::open(&sym_dir.0).await.is_err());

    let ro_dir = TempDir::new("ro-non-wal")?;
    let mut stmts = SCHEMA.to_vec();
    stmts.push("PRAGMA user_version = 4");
    stmts.push("INSERT INTO meta (key, value) VALUES ('backup_key', 'backup_val')");
    seed_raw_db(&ro_dir.0, &stmts).await?;
    let db_path = ro_dir.0.join("mesh.db");
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444))?;

    let ro_store = SqliteStore::open(&ro_dir.0).await?;
    assert_eq!(
        ro_store.get_meta("backup_key").await?.as_deref(),
        Some("backup_val")
    );
    let mode = std::fs::symlink_metadata(&db_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o444, "只读库权限不得被 chmod 篡改");
    drop(ro_store);
    std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[tokio::test]
async fn agent_models_profiles_meta_blob_and_seq_max_diagnostics() -> Result<(), StoreError> {
    let store = SqliteStore::open_in_memory().await?;
    assert!(matches!(
        store.save_agent_profiles("missing", &[]).await,
        Err(StoreError::Conflict(_))
    ));

    let mut s = sample_session("s-prof", "档案测试", "/tmp", 10, false);
    s.agent_models.insert(
        ProviderKind::Claude,
        ModelPref {
            model: "claude-sonnet".into(),
            effort: Some("high".into()),
            fast: true,
            thinking: false,
            context_tier: None,
        },
    );
    store.save_session(&s).await?;
    let loaded = store
        .get_session("s-prof")
        .await?
        .ok_or_else(|| StoreError::Query("missing s-prof".into()))?;
    assert_eq!(
        loaded
            .agent_models
            .get(&ProviderKind::Claude)
            .map(|p| p.model.as_str()),
        Some("claude-sonnet")
    );
    let profile = AgentProfile {
        provider: ProviderKind::Claude,
        model: "claude-sonnet".into(),
        effort: Some("high".into()),
        fast: true,
        thinking: false,
        context_tier: None,
        external_id: Some("ext-keep".into()),
        last_seq: 42,
    };
    store.save_agent_profiles("s-prof", &[profile]).await?;
    store.save_session_switch_events(&s, &[], vec![]).await?;
    let kept = store.get_agent_profiles("s-prof").await?;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].external_id.as_deref(), Some("ext-keep"));
    assert_eq!(kept[0].last_seq, 42);

    sqlx::query("INSERT INTO meta (key, value) VALUES ('blob_key', X'FFFE')")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    assert_eq!(store.get_meta("blob_key").await?, None);

    sqlx::query("INSERT INTO events (seq, ts, session_id, event_type, payload_json) VALUES (?, 1, 's', 'text_delta', '{}')")
        .bind(i64::MAX)
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    let err = match store
        .append_event(
            Some("s"),
            Event::TextDelta {
                text: "over".into(),
            },
        )
        .await
    {
        Ok(_) => return Err(StoreError::Query("i64::MAX 后不应写入成功".into())),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("i64::MAX"),
        "应含 seq 上限诊断信息: {err}"
    );
    Ok(())
}

#[tokio::test]
async fn compact_handle_stays_locked_on_drop_and_closes_before_releasing_db_lock()
-> Result<(), StoreError> {
    let dir = TempDir::new("compact-close-track")?;
    let store = std::sync::Arc::new(SqliteStore::open(dir.path()).await?);
    let writer_pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("mesh.db")),
    )
    .await
    .map_err(query_err)?;
    let write_tx = writer_pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let s1 = std::sync::Arc::clone(&store);
    let notified = store.compact_entered.notified();
    let mut fut = Box::pin(async move { s1.compact().await });
    tokio::select! {
        _ = &mut fut => panic!("compact should block on write_tx"),
        _ = notified => {}
    }
    drop(fut);
    tokio::task::yield_now().await;
    assert!(store.compact_lock.try_lock().is_err());
    assert!(
        crate::util::lock_unpoisoned(&store.compact_state)
            .handle
            .is_some()
    );
    write_tx.rollback().await.map_err(query_err)?;
    writer_pool.close().await;
    store.close().await;
    {
        let st = crate::util::lock_unpoisoned(&store.compact_state);
        assert!(st.closing && st.handle.is_none());
    }
    // close() 后再调用 compact() 必须原子拒绝且不得遗留任何句柄。
    assert!(store.compact().await.is_err());
    assert!(
        crate::util::lock_unpoisoned(&store.compact_state)
            .handle
            .is_none()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn open_and_open_readonly_reject_hardlinked_db_and_wal() -> Result<(), StoreError> {
    let dir = TempDir::new("hardlink-db")?;
    let store = SqliteStore::open(dir.path()).await?;
    store.close().await;
    let alias_db = dir.path().join("alias.db");
    std::fs::hard_link(dir.path().join("mesh.db"), &alias_db).map_err(fs_err)?;
    assert!(SqliteStore::open(dir.path()).await.is_err());
    assert!(SqliteStore::open_readonly(dir.path()).await.is_err());
    std::fs::remove_file(&alias_db).map_err(fs_err)?;

    let wal = dir.path().join("mesh.db-wal");
    std::fs::write(&wal, b"stub").map_err(fs_err)?;
    let alias_wal = dir.path().join("alias.wal");
    std::fs::hard_link(&wal, &alias_wal).map_err(fs_err)?;
    assert!(SqliteStore::open(dir.path()).await.is_err());
    assert!(SqliteStore::open_readonly(dir.path()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn schema_rejects_composite_pk_and_partial_links_unique_index() -> Result<(), StoreError> {
    let dir = TempDir::new("schema-pk-partial")?;
    let store = SqliteStore::open(dir.path()).await?;
    store.close().await;
    let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(dir.path().join("mesh.db"));
    let pool = sqlx::SqlitePool::connect_with(opts)
        .await
        .map_err(query_err)?;
    sqlx::query("DROP TABLE meta")
        .execute(&pool)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "CREATE TABLE meta (key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (key, value))",
    )
    .execute(&pool)
    .await
    .map_err(query_err)?;
    pool.close().await;
    assert!(matches!(
        SqliteStore::open(dir.path()).await,
        Err(StoreError::Init(_))
    ));

    let dir2 = TempDir::new("schema-partial-uniq")?;
    let store2 = SqliteStore::open(dir2.path()).await?;
    store2.close().await;
    let opts2 = sqlx::sqlite::SqliteConnectOptions::new().filename(dir2.path().join("mesh.db"));
    let pool2 = sqlx::SqlitePool::connect_with(opts2)
        .await
        .map_err(query_err)?;
    sqlx::query("DROP TABLE links")
        .execute(&pool2)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "CREATE TABLE links (id TEXT PRIMARY KEY, name TEXT NOT NULL, \
         token_hash TEXT NOT NULL, paired_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL)",
    )
    .execute(&pool2)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "CREATE UNIQUE INDEX idx_links_partial ON links(token_hash) WHERE token_hash != ''",
    )
    .execute(&pool2)
    .await
    .map_err(query_err)?;
    pool2.close().await;
    assert!(matches!(
        SqliteStore::open(dir2.path()).await,
        Err(StoreError::Init(_))
    ));
    Ok(())
}

#[tokio::test]
async fn corrupt_agent_profiles_errors_and_over_64_types_sql_in_filters() -> Result<(), StoreError>
{
    let dir = TempDir::new("profiles-and-in")?;
    let store = SqliteStore::open(dir.path()).await?;
    let mut s = sample_session("s-prof", "档案", "/tmp", 1, false);
    store.save_session(&s).await?;
    sqlx::query("UPDATE sessions SET agent_profiles_json = '{bad-json' WHERE id = 's-prof'")
        .execute(&store.pool)
        .await
        .map_err(query_err)?;
    s.agent_models.insert(
        mesh_protocol::ProviderKind::Mock,
        mesh_protocol::ModelPref {
            model: "m".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
        },
    );
    assert!(matches!(
        store.save_session(&s).await,
        Err(StoreError::Codec(_))
    ));
    let kept: Option<String> =
        sqlx::query_scalar("SELECT agent_profiles_json FROM sessions WHERE id = 's-prof'")
            .fetch_one(&store.pool)
            .await
            .map_err(query_err)?;
    assert_eq!(kept.as_deref(), Some("{bad-json"));

    // > 64 种 event_type 时 SQL IN 子句仍精确过滤目标事件。
    store
        .append_event(
            Some("s-prof"),
            Event::TextDelta {
                text: "keep".into(),
            },
        )
        .await?;
    let mut many: Vec<String> = (0..70).map(|i| format!("custom_{i}")).collect();
    many.push("text_delta".into());
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let got = store
        .list_session_events_range_by_types("s-prof", None, None, &refs, 10)
        .await?;
    assert_eq!(got.len(), 1);

    // 取消附件批编码任务时，已落盘的 .bin 附件由前置 BlobCleanupGuard 自动清理。
    let raw = b"cancel-mid-batch-blob-bytes";
    let digest = crate::util::sha256_hex(raw);
    let blob_file = dir
        .attachments_dir()
        .join(&digest[..2])
        .join(format!("{digest}.bin"));
    let (ev, _) = super::test_support::user_image_event("img", "a.png", raw);
    let mut guard = super::attachments::BlobCleanupGuard::new(
        store.pool.clone(),
        store.blob_tracker.clone(),
        Some(dir.attachments_dir()),
        Vec::new(),
        Vec::new(),
    );
    let mut prep = super::attachments::encode_for_storage(
        &store.pool,
        &store.blob_tracker,
        Some(&dir.attachments_dir()),
        ev,
    )
    .await?;
    guard.extend(
        std::mem::take(&mut prep.created_blobs),
        std::mem::take(&mut prep.blob_guards),
    );
    assert!(blob_file.is_file());
    drop(prep);
    drop(guard);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while blob_file.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| StoreError::Query("取消后未及时清理附件".into()))?;
    store.close().await;
    Ok(())
}

#[tokio::test]
async fn additive_v4_column_migrates_legacy_v4_db_and_backfills_last_user_message_at()
-> Result<(), StoreError> {
    let dir = TempDir::new("v4-additive-user-msg")?;
    let legacy_sessions = SCHEMA
        .iter()
        .find(|s| s.starts_with("CREATE TABLE sessions "))
        .ok_or_else(|| StoreError::Init("缺少 sessions DDL".into()))?
        .replace("last_user_message_at INTEGER NOT NULL DEFAULT 0, ", "");
    let mut stmts: Vec<&str> = SCHEMA
        .iter()
        .map(|s| {
            if s.starts_with("CREATE TABLE sessions ") {
                legacy_sessions.as_str()
            } else {
                *s
            }
        })
        .collect();
    stmts.push("PRAGMA user_version = 4");
    stmts.push(
        "INSERT INTO sessions (id, title, provider, model, cwd, permission, status, archived, created_at, updated_at) \
         VALUES ('s-old', '旧会话', 'codex', 'gpt-5', '/tmp', 'auto', 'idle', 0, 100, 500)",
    );
    let before = seed_raw_db(&dir.0, &stmts).await?;
    // 只读打开未升级的旧 v4 库必须安全拒绝且不改写磁盘文件。
    assert!(SqliteStore::open_readonly(&dir.0).await.is_err());
    let after_ro =
        std::fs::read(dir.0.join("mesh.db")).map_err(|e| StoreError::Query(e.to_string()))?;
    assert_eq!(before, after_ro.as_slice());

    // 可写打开自动原子补齐 last_user_message_at 并以原 updated_at 回填。
    let store = SqliteStore::open(&dir.0).await?;
    let loaded = store
        .get_session("s-old")
        .await?
        .ok_or_else(|| StoreError::Query("应读取到旧会话".into()))?;
    assert_eq!(loaded.created_at, 100);
    assert_eq!(loaded.updated_at, 500);
    assert_eq!(loaded.last_user_message_at, 500);
    store.close().await;
    Ok(())
}
