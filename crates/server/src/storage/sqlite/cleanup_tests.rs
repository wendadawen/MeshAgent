use super::test_support::{sample_session, user_image_event};
use super::*;

type Raw = (i64, i64, Option<String>, String, String);

async fn rows(pool: &SqlitePool) -> Result<Vec<Raw>, sqlx::Error> {
    sqlx::query_as("SELECT seq, ts, session_id, event_type, payload_json FROM events ORDER BY seq")
        .fetch_all(pool)
        .await
}

#[tokio::test]
async fn cleanup_preserves_every_decodable_event_and_backs_up_once()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = test_support::TempDir::new("cleanup")?;
    let store = SqliteStore::open(dir.path()).await?;
    let session = sample_session("s", "保留", "/tmp", 1, false);
    store.save_session(&session).await?;
    let (img, _) = user_image_event("照片", "s.png", b"image");
    let first = store.append_event(Some("s"), img).await?;
    store
        .append_event(
            None,
            Event::SessionUpdated {
                session: Box::new(session),
            },
        )
        .await?;
    store.shutdown_search().await;
    sqlx::query("UPDATE sessions SET agent_profiles_json=?")
        .bind(r#"[{"provider":"cursor","model":"out"},{"provider":"agy","model":"keep","external_id":"abc","last_seq":1}]"#)
        .execute(&store.pool).await?;
    for (ty, payload) in [
        (
            "agent_switched",
            r#"{"type":"agent_switched","to_provider":"cursor","to_model":"old"}"#,
        ),
        (
            "turn_finished",
            r#"{"type":"turn_finished","turn_id":"t","ok":true,"duration_ms":1,"usage":{"input_tokens":1}}"#,
        ),
        (
            "text_delta",
            r#"{ "type": "text_delta", "text": "保留原始空格" }"#,
        ),
        (
            "session_updated",
            r#"{"type":"session_updated","session":{"provider":"cursor"}}"#,
        ),
    ] {
        sqlx::query("INSERT INTO events(ts,session_id,event_type,payload_json) VALUES (123,?,?,?)")
            .bind((ty != "session_updated").then_some("s"))
            .bind(ty)
            .bind(payload)
            .execute(&store.pool)
            .await?;
    }
    sqlx::query("DELETE FROM meta WHERE key='event_contract'")
        .execute(&store.pool)
        .await?;
    let before = rows(&store.pool).await?;
    let valid = before
        .iter()
        .filter(|r| serde_json::from_str::<Event>(&r.4).is_ok())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(valid.len(), 3);
    store.close().await;
    // 模拟升级前没有指针映射的旧库，备份保留旧模式，离线转换不影响原始事件。
    {
        let db = rusqlite::Connection::open(dir.path().join("mesh.db"))?;
        db.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;")?;
        assert_eq!(
            db.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))?,
            0
        );
    }
    let store = SqliteStore::open(dir.path()).await?;
    // 转换前就打开的池内连接会先报旧值，以新连接读到的文件为准。
    assert_eq!(
        rusqlite::Connection::open(dir.path().join("mesh.db"))?.query_row(
            "PRAGMA auto_vacuum",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert_eq!(rows(&store.pool).await?, valid);
    assert_eq!(store.latest_seq().await?, 6);
    let profiles = store.get_agent_profiles("s").await?;
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].external_id.as_deref(), Some("abc"));
    assert_eq!(store.list_sessions(false).await?.len(), 1);
    assert_eq!(store.list_events_since(0, 1).await?, [first]);
    assert_eq!(
        store.get_meta("event_contract").await?.as_deref(),
        Some("1")
    );
    let after = store
        .append_event(
            Some("s"),
            Event::TextDelta {
                text: "续写".into(),
            },
        )
        .await?;
    assert_eq!(after.seq, 7);
    store.close().await;
    let store = SqliteStore::open(dir.path()).await?;
    let backup = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(dir.path().join("mesh.before-cleanup.db"))
            .read_only(true),
    )
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA auto_vacuum")
            .fetch_one(&backup)
            .await?,
        0
    );
    assert_eq!(rows(&backup).await?, before);
    backup.close().await;
    store.close().await;

    // 备份留 7 天，之后启动时清掉。
    let path = dir.path().join("mesh.before-cleanup.db");
    let week = std::time::Duration::from_secs(8 * 24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(std::time::SystemTime::now() - week)?;
    SqliteStore::open(dir.path()).await?.close().await;
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn cleanup_failure_preserves_original_and_marker() -> Result<(), Box<dyn std::error::Error>> {
    let dir = test_support::TempDir::new("rollback")?;
    let store = SqliteStore::open(dir.path()).await?;
    store.shutdown_search().await;
    sqlx::query("DELETE FROM meta WHERE key='event_contract'")
        .execute(&store.pool)
        .await?;
    sqlx::query("INSERT INTO events(ts,event_type,payload_json) VALUES (1,'removed','{}'),(2,'text_delta','{')").execute(&store.pool).await?;
    let before = rows(&store.pool).await?;
    store.close().await;
    let backup = dir.path().join("mesh.before-cleanup.db");
    std::fs::create_dir(&backup)?;
    assert!(SqliteStore::open(dir.path()).await.is_err());
    std::fs::remove_dir(&backup)?;
    assert!(SqliteStore::open(dir.path()).await.is_err());
    assert!(backup.is_file());
    let read = SqliteStore::open_readonly(dir.path()).await?;
    assert_eq!(rows(&read.pool).await?, before);
    assert_eq!(read.get_meta("event_contract").await?, None);
    read.close().await;
    Ok(())
}

#[tokio::test]
async fn clean_exit_marker_requires_drain_and_recovery_seeks_watermark()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = test_support::TempDir::new("exit")?;
    let store = SqliteStore::open(dir.path()).await?;
    let statement = "SELECT DISTINCT e.session_id FROM events e JOIN sessions s ON s.id=e.session_id
        WHERE e.seq>? AND e.event_type IN ('queue_updated','approval_requested','question_requested')";
    let plan: Vec<(i64, i64, i64, String)> =
        sqlx::query_as(&format!("EXPLAIN QUERY PLAN {statement}"))
            .bind(1)
            .fetch_all(&store.pool)
            .await?;
    assert!(
        plan.iter()
            .any(|row| row.3.contains("SEARCH e ") && row.3.contains(">?")),
        "{plan:?}"
    );
    assert_eq!(store.get_meta("clean_exit").await?, None);
    store.close().await;
    let ro = SqliteStore::open_readonly(dir.path()).await?;
    assert_eq!(ro.get_meta("clean_exit").await?.as_deref(), Some("1"));
    ro.close().await;
    let store = SqliteStore::open(dir.path()).await?;
    assert_eq!(store.get_meta("clean_exit").await?, None);
    drop(store);
    let ro = SqliteStore::open_readonly(dir.path()).await?;
    assert_eq!(ro.get_meta("clean_exit").await?, None);
    ro.close().await;
    Ok(())
}

#[tokio::test]
async fn unclean_restart_checks_integrity_before_writing() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = test_support::TempDir::new("integrity-crash")?;
    let store = SqliteStore::open(dir.path()).await?;
    store.shutdown_search().await;
    {
        let mut conn = store.pool.acquire().await?;
        for sql in [
            "CREATE TABLE invariant(n INTEGER CHECK(n>0))",
            "PRAGMA ignore_check_constraints=ON",
            "INSERT INTO invariant VALUES(0)",
        ] {
            sqlx::query(sql).execute(&mut *conn).await?;
        }
    }
    store.pool.close().await;
    drop(store);
    let err = SqliteStore::open(dir.path())
        .await
        .err()
        .ok_or("异常停机后未检查约束")?;
    assert!(err.to_string().contains("完整性校验失败"), "{err}");
    Ok(())
}

#[tokio::test]
async fn escalation_events_are_removed_and_keep_question_with_user()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = test_support::TempDir::new("drop-escalations")?;
    let store = SqliteStore::open(dir.path()).await?;
    let question = |id: &str| {
        format!(
            r#"{{"type":"question_requested","request":{{"id":"{id}","session_id":"s","items":[],"deferred":true,"awaiting_parent":true,"created_at":1}}}}"#
        )
    };
    sqlx::query(
        "INSERT INTO events(ts,session_id,event_type,payload_json) VALUES \
         (1,'s','question_requested',?),(2,'s','question_requested',?),\
         (3,'s','request_escalated','{\"type\":\"request_escalated\",\"request_id\":\"up\"}')",
    )
    .bind(question("up"))
    .bind(question("kept"))
    .execute(&store.pool)
    .await?;
    sqlx::query("DELETE FROM meta WHERE key='escalations_removed'")
        .execute(&store.pool)
        .await?;
    store.close().await;

    let store = SqliteStore::open(dir.path()).await?;
    let flags: Vec<(String, bool)> = sqlx::query_as(
        "SELECT json_extract(payload_json,'$.request.id'), \
                json_extract(payload_json,'$.request.awaiting_parent') \
         FROM events ORDER BY seq",
    )
    .fetch_all(&store.pool)
    .await?;
    assert_eq!(flags, [("up".into(), false), ("kept".into(), true)]);
    assert_eq!(
        store.get_meta("escalations_removed").await?.as_deref(),
        Some("1")
    );
    Ok(())
}
