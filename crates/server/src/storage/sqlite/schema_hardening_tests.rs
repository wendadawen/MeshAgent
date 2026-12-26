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
