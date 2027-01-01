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
    let store = SqliteStore::open(dir.path()).await?;
    assert_eq!(rows(&store.pool).await?, valid);
    let profiles = store.get_agent_profiles("s").await?;
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].external_id.as_deref(), Some("abc"));
    assert_eq!(store.list_sessions(false, None).await?.len(), 1);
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
    assert_eq!(rows(&backup).await?, before);
    backup.close().await;
    store.close().await;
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
