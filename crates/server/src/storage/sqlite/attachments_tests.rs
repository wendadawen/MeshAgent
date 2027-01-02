use super::*;
use crate::storage::SqliteStore;
use crate::storage::sqlite::test_support::{TempDir, assert_user_image_b64, user_image_event};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn hydrate_slice(attachments_dir: &Path, imgs: &mut [ImageAttachment]) {
    hydrate_slice_cached(
        attachments_dir,
        imgs,
        &mut HashMap::new(),
        &mut HashMap::new(),
    );
}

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
    let batch = store
        .catchup_candidates(0, Some(original[1].seq), 16)
        .await?;
    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|e| store.needs_images(e)));
    let cost = serde_json::to_vec(&mesh_protocol::ServerFrame::Event {
        envelope: original[0].clone(),
    })?
    .len();
    assert!(
        store
            .catchup_images(batch.clone(), cost - 1)
            .await?
            .is_empty()
    );
    assert_eq!(store.catchup_images(batch, cost).await?, original[..1]);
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
    assert!(crate::storage::sqlite::pages::trim_history_bytes(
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
    cleanup_unreferenced_blobs(&store.pool, &store.blob_tracker, Some(&att_dir), &created_a).await;
    assert!(blob_path.is_file(), "活跃事务 B 复用期间回滚 A 误删活图");
    assert_eq!(store.prune_orphan_attachments().await?, 0);
    assert!(blob_path.is_file(), "prune_orphan_attachments 误删活跃活图");

    let env = crate::storage::sqlite::codec::insert_prepared_event(
        store.pool.acquire().await?,
        Some("s-race"),
        prep_b,
    )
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
    cleanup_unreferenced_blobs(
        &store.pool,
        &store.blob_tracker,
        Some(&att_dir),
        &orphan_created,
    )
    .await;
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
    let _env = crate::storage::sqlite::codec::insert_prepared_event(
        store1.pool.acquire().await?,
        Some("s-t"),
        prep_b,
    )
    .await?;
    assert!(
        !remove_blob_if_inactive(&store1.blob_tracker, &att1, &digest, &live_path, seen_gen)?,
        "代际已推进时绝不可误删并发刚提交的活图"
    );
    assert!(live_path.is_file());

    let _hold_in_store1 = store1.blob_tracker.acquire(digest);
    let (ev2, _) = user_image_event("toctou", "live.png", &raw);
    let mut orphan2 = encode_event(&store2, &att2, ev2).await?;
    let created2 = std::mem::take(&mut orphan2.created_blobs);
    let path2 = created2[0].1.clone();
    drop(orphan2);
    cleanup_unreferenced_blobs(&store2.pool, &store2.blob_tracker, Some(&att2), &created2).await;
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
        send_key: None,
    };
    assert!(encode_event(&store2, &att2, partial_event).await.is_err());
    assert!(!blob_path(&att2, &ok_digest).unwrap().exists());
    Ok(())
}

#[tokio::test]
async fn rejects_forged_blob_ref_prefix_on_write_paths() -> TestResult {
    let dir = TempDir::new("att-forge")?;
    let store = SqliteStore::open(dir.path()).await?;
    let mem = SqliteStore::open_in_memory().await?;
    let forged = Event::UserMessage {
        text: "伪造内部引用".into(),
        images: vec![ImageAttachment {
            name: "steal.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("{BLOB_REF_PREFIX}{}", "a".repeat(64)),
        }],
        send_key: None,
    };
    assert!(matches!(
        store.append_event(Some("s1"), forged.clone()).await,
        Err(StoreError::Codec(_))
    ));
    assert!(matches!(
        mem.append_event(Some("s1"), forged).await,
        Err(StoreError::Codec(_))
    ));
    let mut imgs = [ImageAttachment {
        name: "lead.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("  {BLOB_REF_PREFIX}{}", "b".repeat(64)),
    }];
    let (mut created, mut guards) = (Vec::new(), Vec::new());
    assert!(matches!(
        externalize_slice(
            &store.blob_tracker,
            &dir.attachments_dir(),
            &mut imgs,
            &mut created,
            &mut guards
        ),
        Err(StoreError::Codec(_))
    ));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn store_and_hydrate_reject_symlink_blobs() -> TestResult {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("att-symlink")?;
    let att_dir = dir.attachments_dir();
    let raw = b"secret-image-payload";
    let digest = crate::util::sha256_hex(raw);
    let target = blob_path(&att_dir, &digest).unwrap();
    fs::create_dir_all(target.parent().unwrap())?;
    let secret = dir.path().join("secret.bin");
    fs::write(&secret, b"top-secret")?;
    symlink(&secret, &target)?;

    let tracker = BlobTracker::default();
    assert!(store_blob(&tracker, &att_dir, raw).is_err());

    let mut imgs = [ImageAttachment {
        name: "sym.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("{BLOB_REF_PREFIX}{digest}"),
    }];
    hydrate_slice(&att_dir, &mut imgs);
    assert!(imgs[0].data_base64.is_empty(), "软链附件必须拒读并清空");

    // 分桶目录为软链时，remove_blob_if_inactive 必须拒绝删除目标文件。
    let outside_dir = dir.path().join("outside-bucket");
    fs::create_dir_all(&outside_dir)?;
    let victim_digest = "b".repeat(64);
    let victim_file = outside_dir.join(format!("{victim_digest}.bin"));
    fs::write(&victim_file, b"keep-outside")?;
    let linked_bucket = att_dir.join(&victim_digest[..2]);
    symlink(&outside_dir, &linked_bucket)?;
    let linked_blob = linked_bucket.join(format!("{victim_digest}.bin"));
    let seen_gen = tracker.commit_gen();
    assert!(
        remove_blob_if_inactive(&tracker, &att_dir, &victim_digest, &linked_blob, seen_gen)
            .is_err()
    );
    assert!(victim_file.is_file(), "不得穿透软链分桶目录删除外部文件");
    Ok(())
}

#[tokio::test]
async fn prune_skips_events_table_scan_when_attachments_has_no_bin_files() -> TestResult {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr as _;

    let dir = TempDir::new("att-empty-prune")?;
    let att_dir = dir.attachments_dir();
    fs::create_dir_all(att_dir.join("ab"))?;
    // 故意构造无 events 表的内存库：若 prune 企图扫描 events 表会直接报错。
    let empty_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::from_str("sqlite::memory:")?)
        .await?;
    let tracker = BlobTracker::default();
    assert_eq!(
        prune_orphan_blobs(&empty_pool, &tracker, &att_dir).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn hydrate_events_reuses_page_cache_for_duplicate_blob_refs() -> TestResult {
    let dir = TempDir::new("att-page-cache")?;
    let store = SqliteStore::open(dir.path()).await?;
    let dup_raw = [0x89, b'P', b'N', b'G', 7, 7, 7, 7, 8, 8, 8, 8];
    let uniq_raw = [0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];
    let (ev1, dup_b64) = user_image_event("第一条同图", "dup1.png", &dup_raw);
    let (ev2, uniq_b64) = user_image_event("唯一图", "uniq.png", &uniq_raw);
    let (ev3, _) = user_image_event("第二条同图", "dup2.png", &dup_raw);
    store.append_event(Some("s-dup"), ev1).await?;
    store.append_event(Some("s-dup"), ev2).await?;
    store.append_event(Some("s-dup"), ev3).await?;

    let mut candidates = store.history_candidates("s-dup", None, 10).await?;
    assert_eq!(candidates.len(), 3);
    hydrate_events(Some(&dir.attachments_dir()), &mut candidates);
    assert_user_image_b64(&candidates[0].event, &dup_b64);
    assert_user_image_b64(&candidates[1].event, &uniq_b64);
    assert_user_image_b64(&candidates[2].event, &dup_b64);

    // 验证频次=1 的唯一图绝不写入 cache，频次>1 在末次命中后从 cache 移出归零。
    let dup_digest = crate::util::sha256_hex(&dup_raw);
    let uniq_digest = crate::util::sha256_hex(&uniq_raw);
    let mut remaining =
        HashMap::from([(dup_digest.clone(), 2usize), (uniq_digest.clone(), 1usize)]);
    let mut cache = HashMap::new();
    let mut imgs = [
        ImageAttachment {
            name: "u.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("{BLOB_REF_PREFIX}{uniq_digest}"),
        },
        ImageAttachment {
            name: "d1.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("{BLOB_REF_PREFIX}{dup_digest}"),
        },
    ];
    hydrate_slice_cached(
        &dir.attachments_dir(),
        &mut imgs,
        &mut remaining,
        &mut cache,
    );
    assert!(
        !cache.contains_key(&uniq_digest),
        "唯一图不得入缓存翻倍内存"
    );
    assert!(cache.contains_key(&dup_digest), "重复图首次命中应入缓存");
    let mut last_dup = [ImageAttachment {
        name: "d2.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("{BLOB_REF_PREFIX}{dup_digest}"),
    }];
    hydrate_slice_cached(
        &dir.attachments_dir(),
        &mut last_dup,
        &mut remaining,
        &mut cache,
    );
    assert!(cache.is_empty(), "末次命中应直接移出缓存不留冗余拷贝");
    assert_eq!(imgs[0].data_base64, uniq_b64);
    assert_eq!(imgs[1].data_base64, dup_b64);
    assert_eq!(last_dup[0].data_base64, dup_b64);
    Ok(())
}

#[tokio::test]
async fn gc_protects_live_blobs_in_partially_corrupted_events_and_ignores_text_refs() -> TestResult
{
    let dir = TempDir::new("att-gc-partial")?;
    let store = SqliteStore::open(dir.path()).await?;
    let att_dir = dir.attachments_dir();
    let live_raw = b"live-image-in-partial-corrupt-event";
    let live_digest = crate::util::sha256_hex(live_raw);
    let text_only_digest = "c".repeat(64);
    let malformed_digest = "d".repeat(64);
    let orphan_digest = "e".repeat(64);

    for (digest, bytes) in [
        (live_digest.as_str(), live_raw.as_slice()),
        (text_only_digest.as_str(), b"text-only-orphan"),
        (malformed_digest.as_str(), b"malformed-json-live"),
        (orphan_digest.as_str(), b"true-orphan"),
    ] {
        let p = blob_path(&att_dir, digest).unwrap();
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, bytes)?;
    }

    // 1. 非图片字段缺失/类型错误导致 Event 反序列化失败，但 images 数组仍引用 live_digest。
    let partial_json = format!(
        r#"{{"type":"user_message","text":12345,"images":[{{"name":"a.png","mime_type":"image/png","data_base64":"  {BLOB_REF_PREFIX}{live_digest}"}}]}}"#
    );
    // 2. 合法事件但仅在 text 中提及前缀，不得钉死孤儿。
    let text_ref_json = format!(
        r#"{{"type":"user_message","text":"see {BLOB_REF_PREFIX}{text_only_digest}","images":[]}}"#
    );
    // 3. 截断/非法 JSON 但含摘要引用，保守保留防止误删。
    let broken_json =
        format!(r#"{{"type":"user_message","images":[{BLOB_REF_PREFIX}{malformed_digest}"#);
    for payload in [partial_json, text_ref_json, broken_json] {
        sqlx::query(
            "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', 'user_message', ?)",
        )
        .bind(payload)
        .execute(&store.pool)
        .await?;
    }

    let removed = store.prune_orphan_attachments().await?;
    assert_eq!(removed, 2, "仅应清理 text-only 与 true-orphan");
    assert!(blob_path(&att_dir, &live_digest).unwrap().is_file());
    assert!(blob_path(&att_dir, &malformed_digest).unwrap().is_file());
    assert!(!blob_path(&att_dir, &text_only_digest).unwrap().exists());
    assert!(!blob_path(&att_dir, &orphan_digest).unwrap().exists());
    Ok(())
}

#[tokio::test]
async fn store_blob_heals_corrupted_file_and_hydrate_rejects_bad_digest() -> TestResult {
    let dir = TempDir::new("att-sha256")?;
    let store = SqliteStore::open(dir.path()).await?;
    let att_dir = dir.attachments_dir();
    let raw = [0x89, b'P', b'N', b'G', 10, 20, 30, 40, 50, 60];
    let digest = crate::util::sha256_hex(&raw);
    let path = blob_path(&att_dir, &digest).unwrap();
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, b"corrupted-truncated")?;

    // 水合阶段必须校验 SHA-256，坏文件清空而不是透传给客户端。
    let mut imgs = [ImageAttachment {
        name: "bad.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("  {BLOB_REF_PREFIX}{digest}"),
    }];
    hydrate_slice(&att_dir, &mut imgs);
    assert!(imgs[0].data_base64.is_empty());

    // 重传同内容时 store_blob 必须发现摘要不符并原子重写自愈。
    let (ev, b64) = user_image_event("重传自愈", "heal.png", &raw);
    let env = store.append_event(Some("s-heal"), ev).await?;
    assert_eq!(fs::read(&path)?, raw);
    let loaded = store
        .list_session_events_range("s-heal", Some(env.seq), Some(env.seq), 1)
        .await?;
    assert_user_image_b64(&loaded[0].event, &b64);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hardlink_blob_is_rejected_symmetrically_by_store_budget_and_hydrate() -> TestResult {
    let dir = TempDir::new("att-hardlink")?;
    let att_dir = dir.attachments_dir();
    let raw = b"hardlink-sensitive-image";
    let digest = crate::util::sha256_hex(raw);
    let path = blob_path(&att_dir, &digest).unwrap();
    fs::create_dir_all(path.parent().unwrap())?;
    let victim = dir.path().join("victim.bin");
    fs::write(&victim, raw)?;
    fs::hard_link(&victim, &path)?;

    let tracker = BlobTracker::default();
    assert!(verify_blob_file(&att_dir, &path).is_err());
    assert!(store_blob(&tracker, &att_dir, raw).is_err());
    assert_eq!(
        verified_blob_base64_len(&att_dir, &format!("{BLOB_REF_PREFIX}{digest}")),
        Some(0)
    );
    let mut imgs = [ImageAttachment {
        name: "hl.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("{BLOB_REF_PREFIX}{digest}"),
    }];
    hydrate_slice(&att_dir, &mut imgs);
    assert!(imgs[0].data_base64.is_empty());
    Ok(())
}

#[tokio::test]
async fn leading_whitespace_blob_ref_is_consistent_across_has_blob_and_hydrate() -> TestResult {
    let dir = TempDir::new("att-ws-ref")?;
    let att_dir = dir.attachments_dir();
    let raw = b"leading-ws-image-data";
    let digest = crate::util::sha256_hex(raw);
    let path = blob_path(&att_dir, &digest).unwrap();
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, raw)?;

    let ev = Event::UserMessage {
        text: "ws".into(),
        images: vec![ImageAttachment {
            name: "ws.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("  {BLOB_REF_PREFIX}{digest}"),
        }],
        send_key: None,
    };
    assert!(has_blob(&ev));
    assert_eq!(
        verified_blob_base64_len(&att_dir, &format!("  {BLOB_REF_PREFIX}{digest}")),
        Some(STANDARD.encode(raw).len())
    );
    let mut envs = vec![EventEnvelope {
        seq: 1,
        ts: 1,
        session_id: Some("s1".into()),
        event: ev,
    }];
    hydrate_events(Some(&att_dir), &mut envs);
    assert_user_image_b64(&envs[0].event, &STANDARD.encode(raw));
    Ok(())
}

#[tokio::test]
async fn cleanup_guard_drop_triggers_async_orphan_removal() -> TestResult {
    let dir = TempDir::new("att-drop-cleanup")?;
    let store = SqliteStore::open(dir.path()).await?;
    let att_dir = dir.attachments_dir();
    let raw = b"aborted-before-sql-commit";
    let digest = crate::util::sha256_hex(raw);
    let path = blob_path(&att_dir, &digest).unwrap();
    let (ev, _) = user_image_event("abort", "abort.png", raw);
    let mut prep = encode_event(&store, &att_dir, ev).await?;
    assert!(path.is_file());
    let guard = BlobCleanupGuard::new(
        store.pool.clone(),
        store.blob_tracker.clone(),
        Some(att_dir),
        std::mem::take(&mut prep.created_blobs),
        std::mem::take(&mut prep.blob_guards),
    );
    drop(guard);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn extract_referenced_digests_handles_non_ascii_utf8_boundaries_without_panic() {
    let valid_digest = "f".repeat(64);
    let zh_cut = format!("{}{}", "a".repeat(63), "中文损坏");
    let emoji_cut = format!("{}{}", "b".repeat(62), "🚀🔥损坏");
    let malformed = format!(
        r#"{{"broken":"{BLOB_REF_PREFIX}{zh_cut}","e":"{BLOB_REF_PREFIX}{emoji_cut}","ok":"{BLOB_REF_PREFIX}{valid_digest}中文""#
    );
    let mut out = HashSet::new();
    extract_referenced_digests(&malformed, &mut out);
    assert_eq!(out.len(), 1);
    assert!(out.contains(&valid_digest));
}

#[tokio::test]
async fn summary_reads_image_references_without_hydration() -> TestResult {
    let dir = TempDir::new("summary")?;
    let mut store = SqliteStore::open_in_memory().await?;
    store.attachments_dir = Some(dir.attachments_dir());
    let (image, _) = user_image_event("请查看", "图.png", &[1; 256]);
    store.append_event(Some("s"), image).await?;
    let page = store
        .summary_events_desc("s", None, None, &["user_message"], 1)
        .await?;
    assert!(event_has_image(&page[0].event, |i| i
        .data_base64
        .starts_with(BLOB_REF_PREFIX)));
    Ok(())
}
