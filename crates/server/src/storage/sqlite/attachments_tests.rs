use super::*;
use crate::storage::SqliteStore;
use crate::storage::sqlite::test_support::{TempDir, assert_user_image_b64, user_image_event};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn encode_event(
    store: &SqliteStore,
    att_dir: &Path,
    event: Event,
) -> Result<PreparedEvent, StoreError> {
    encode_for_storage(&store.pool, &store.blob_tracker, Some(att_dir), event).await
}

#[tokio::test]
async fn history_preflights_blob_lengths_before_reading_any_image() -> TestResult {
    let dir = TempDir::new("page")?;
    let store = SqliteStore::open(dir.path()).await?;
    let mut original = Vec::new();
    for n in [1025, 1026, 1027] {
        let (ev, _) = user_image_event("含引号\"", "图", &vec![2; n]);
        original.push(store.append_event(Some("s"), ev).await?);
    }
    assert_eq!(store.list_events_since(0, 4).await?, original);
    let mut recent = store.list_recent_events(None, 4).await?;
    recent.reverse();
    assert_eq!(recent, original);
    let mut candidates = store.history_candidates("s", None, 4).await?;
    assert!(
        candidates
            .iter()
            .all(|e| event_has_image(&e.event, |i| i.data_base64.starts_with(BLOB_REF_PREFIX)))
    );
    let budget = serde_json::to_vec(&original[1..])?.len();
    assert!(trim_history_bytes(
        Some(&dir.attachments_dir()),
        &mut candidates,
        budget
    )?);
    assert_eq!(candidates.len(), 2);
    assert!(
        candidates
            .iter()
            .all(|e| event_has_image(&e.event, |i| i.data_base64.starts_with(BLOB_REF_PREFIX)))
    );
    let (page, more) = store
        .finish_history_page(store.history_candidates("s", None, 4).await?, budget)
        .await?;
    assert!(more);
    assert_eq!(page, &original[1..]);
    let (smaller, more) = store.finish_history_page(candidates, budget - 1).await?;
    assert!(more);
    assert_eq!(smaller, &original[2..]);
    Ok(())
}

#[tokio::test]
async fn externalizes_new_images_and_hydrates_on_read() -> TestResult {
    let dir = TempDir::new("att")?;
    let store = SqliteStore::open(dir.path()).await?;
    let (ev, b64) = user_image_event(
        "看图",
        "shot.png",
        &[0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8],
    );
    let env = store.append_event(Some("s1"), ev).await?;
    assert_user_image_b64(&env.event, &b64);

    let stored_json: String = sqlx::query_scalar("SELECT payload_json FROM events WHERE seq = ?")
        .bind(env.seq as i64)
        .fetch_one(&store.pool)
        .await?;
    assert!(stored_json.contains(BLOB_REF_PREFIX) && !stored_json.contains(&b64));

    let loaded = store.list_session_events_before("s1", None, 10).await?;
    assert_user_image_b64(&loaded[0].event, &b64);
    Ok(())
}

#[test]
fn missing_blob_hydrates_to_explicit_empty_data() {
    let dir = std::env::temp_dir().join(format!("mesh-att-missing-{}", uuid::Uuid::new_v4()));
    let mut imgs = [ImageAttachment {
        name: "gone.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("{BLOB_REF_PREFIX}{}", "a".repeat(64)),
    }];
    hydrate_slice(&dir, &mut imgs);
    assert!(imgs[0].data_base64.is_empty());
}

#[tokio::test]
async fn rollback_and_prune_skip_blobs_held_by_concurrent_transaction() -> TestResult {
    let dir = TempDir::new("att-race")?;
    let store = SqliteStore::open(dir.path()).await?;
    let att_dir = dir.attachments_dir();
    let raw = [0x89, b'P', b'N', b'G', 9, 8, 7, 6, 5, 4, 3, 2, 1];
    let (ev_a, b64) = user_image_event("并发同图", "same.png", &raw);
    let (ev_b, _) = user_image_event("并发同图", "same.png", &raw);

    let mut prep_a = encode_event(&store, &att_dir, ev_a).await?;
    let prep_b = encode_event(&store, &att_dir, ev_b).await?;
    assert_eq!(prep_a.created_blobs.len(), 1);
    assert!(prep_b.created_blobs.is_empty());
    let blob_path = prep_a.created_blobs[0].1.clone();
    assert!(blob_path.is_file());

    let created_a = std::mem::take(&mut prep_a.created_blobs);
    drop(prep_a);
    cleanup_unreferenced_blobs(&store.pool, &store.blob_tracker, &created_a).await;
    assert!(blob_path.is_file(), "活跃事务 B 复用期间回滚 A 误删活图");
    assert_eq!(store.prune_orphan_attachments().await?, 0);
    assert!(blob_path.is_file(), "prune_orphan_attachments 误删活跃活图");

    let env =
        crate::storage::sqlite::codec::insert_prepared_event(&store.pool, Some("s-race"), prep_b)
            .await?;
    let loaded = store.list_session_events_before("s-race", None, 10).await?;
    assert_eq!((loaded.len(), loaded[0].seq), (1, env.seq));
    assert_user_image_b64(&loaded[0].event, &b64);

    let (orphan_ev, _) = user_image_event(
        "孤儿",
        "orphan.png",
        &[0x89, b'P', b'N', b'G', 4, 4, 4, 4, 4, 4],
    );
    let mut prep_orphan = encode_event(&store, &att_dir, orphan_ev).await?;
    let orphan_created = std::mem::take(&mut prep_orphan.created_blobs);
    let orphan_path = orphan_created[0].1.clone();
    drop(prep_orphan);
    cleanup_unreferenced_blobs(&store.pool, &store.blob_tracker, &orphan_created).await;
    assert!(
        !orphan_path.exists(),
        "无活跃引用且未入库的孤儿文件应被回收"
    );
    Ok(())
}

#[tokio::test]
async fn commit_gen_blocks_toctou_and_isolates_store_instances() -> TestResult {
    let dir1 = TempDir::new("att-toctou1")?;
    let dir2 = TempDir::new("att-toctou2")?;
    let store1 = SqliteStore::open(dir1.path()).await?;
    let store2 = SqliteStore::open(dir2.path()).await?;
    let (att1, att2) = (dir1.attachments_dir(), dir2.attachments_dir());
    let raw = [0x89, b'P', b'N', b'G', 11, 22, 33, 44, 55, 66];
    let digest = crate::util::sha256_hex(&raw);

    let (ev1, _) = user_image_event("toctou", "live.png", &raw);
    let prep_b = encode_event(&store1, &att1, ev1).await?;
    let live_path = prep_b.created_blobs[0].1.clone();
    let seen_gen = store1.blob_tracker.commit_gen();
    let _env =
        crate::storage::sqlite::codec::insert_prepared_event(&store1.pool, Some("s-t"), prep_b)
            .await?;
    assert!(
        !remove_blob_if_inactive(&store1.blob_tracker, &digest, &live_path, seen_gen)?,
        "代际已推进时绝不可误删并发刚提交的活图"
    );
    assert!(live_path.is_file());

    let _hold_in_store1 = store1.blob_tracker.acquire(digest);
    let (ev2, _) = user_image_event("toctou", "live.png", &raw);
    let mut orphan2 = encode_event(&store2, &att2, ev2).await?;
    let created2 = std::mem::take(&mut orphan2.created_blobs);
    let path2 = created2[0].1.clone();
    drop(orphan2);
    cleanup_unreferenced_blobs(&store2.pool, &store2.blob_tracker, &created2).await;
    assert!(!path2.exists(), "独立实例的孤儿清理不应被其他实例阻塞");
    assert!(path2.parent().is_some_and(Path::is_dir));

    let img_ok = [0x89, b'P', b'N', b'G', 1, 3, 5, 7, 9, 11];
    let img_fail = [0x89, b'P', b'N', b'G', 2, 4, 6, 8, 10, 12];
    let ok_digest = crate::util::sha256_hex(&img_ok);
    let fail_digest = crate::util::sha256_hex(&img_fail);
    fs::create_dir_all(&att2)?;
    fs::write(att2.join(&fail_digest[..2]), b"blocker")?;
    let partial_event = Event::UserMessage {
        text: "partial-fail".into(),
        images: vec![
            ImageAttachment {
                name: "ok.png".into(),
                mime_type: "image/png".into(),
                data_base64: STANDARD.encode(img_ok),
            },
            ImageAttachment {
                name: "fail.png".into(),
                mime_type: "image/png".into(),
                data_base64: STANDARD.encode(img_fail),
            },
        ],
    };
    assert!(encode_event(&store2, &att2, partial_event).await.is_err());
    assert!(!blob_path(&att2, &ok_digest).unwrap().exists());
    Ok(())
}
