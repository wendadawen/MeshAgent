use super::*;
use crate::storage::SqliteStore;
use crate::storage::traits::Store;

#[tokio::test]
async fn history_preflights_blob_lengths_before_reading_any_image()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-page-test-{}", uuid::Uuid::new_v4()));
    let store = SqliteStore::open(&dir).await?;
    let mut original = Vec::new();
    for n in [1025, 1026, 1027] {
        let img = ImageAttachment {
            name: "图".into(),
            mime_type: "image/png".into(),
            data_base64: STANDARD.encode(vec![2; n]),
        };
        original.push(
            store
                .append_event(
                    Some("s"),
                    Event::UserMessage {
                        text: "含引号\"".into(),
                        images: vec![img],
                    },
                )
                .await?,
        );
    }
    // 普通追赶页仍须一次性恢复附图；仅候选页允许携带内部引用。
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
        Some(&dir.join("attachments")),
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
    drop(store);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn externalizes_new_images_and_hydrates_on_read() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-att-test-{}", uuid::Uuid::new_v4()));
    let store = SqliteStore::open(&dir).await?;
    let raw_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];
    let b64 = STANDARD.encode(&raw_bytes);

    let env = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "看图".into(),
                images: vec![ImageAttachment {
                    name: "shot.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: b64.clone(),
                }],
            },
        )
        .await?;
    // 内存返回的广播信封保留原始 base64，不泄漏内部引用前缀。
    match &env.event {
        Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, b64),
        other => panic!("unexpected event: {other:?}"),
    }

    // 数据库原始 payload_json 中存的是紧凑 sha256 引用，而非原始 base64。
    let stored_json: String = sqlx::query_scalar("SELECT payload_json FROM events WHERE seq = ?")
        .bind(env.seq as i64)
        .fetch_one(&store.pool)
        .await?;
    assert!(stored_json.contains(BLOB_REF_PREFIX));
    assert!(!stored_json.contains(&b64));

    // 读回历史自动还原完整 base64。
    let loaded = store.list_session_events_before("s1", None, 10).await?;
    match &loaded[0].event {
        Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, b64),
        other => panic!("unexpected loaded event: {other:?}"),
    }

    let _ = fs::remove_dir_all(&dir);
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
async fn rollback_and_prune_skip_blobs_held_by_concurrent_transaction()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("mesh-att-race-{}", uuid::Uuid::new_v4()));
    let store = SqliteStore::open(&dir).await?;
    let att_dir = dir.join("attachments");
    let raw = vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6, 5, 4, 3, 2, 1];
    let b64 = STANDARD.encode(&raw);
    let make_event = || Event::UserMessage {
        text: "并发同图".into(),
        images: vec![ImageAttachment {
            name: "same.png".into(),
            mime_type: "image/png".into(),
            data_base64: b64.clone(),
        }],
    };

    // 事务 A 先预编码落盘，事务 B 复用同一份 blob 且尚未提交。
    let mut prep_a = encode_for_storage(
        &store.pool,
        &store.blob_tracker,
        Some(&att_dir),
        make_event(),
    )
    .await?;
    let prep_b = encode_for_storage(
        &store.pool,
        &store.blob_tracker,
        Some(&att_dir),
        make_event(),
    )
    .await?;
    assert_eq!(prep_a.created_blobs.len(), 1);
    assert!(prep_b.created_blobs.is_empty());
    let blob_path = prep_a.created_blobs[0].1.clone();
    assert!(blob_path.is_file());

    // 事务 A 失败回滚并释放自身守卫，因事务 B 仍持活跃计数，文件绝不可被删除。
    let created_a = std::mem::take(&mut prep_a.created_blobs);
    drop(prep_a);
    cleanup_unreferenced_blobs(&store.pool, &store.blob_tracker, &created_a).await;
    assert!(blob_path.is_file(), "活跃事务 B 复用期间回滚 A 误删活图");

    // 公开孤儿清理也必须跳过活跃计数 > 0 的摘要。
    assert_eq!(store.prune_orphan_attachments().await?, 0);
    assert!(blob_path.is_file(), "prune_orphan_attachments 误删活跃活图");

    // 事务 B 正常提交后释出守卫，读回图片内容必须完整。
    let env =
        crate::storage::sqlite::codec::insert_prepared_event(&store.pool, Some("s-race"), prep_b)
            .await?;
    let loaded = store.list_session_events_before("s-race", None, 10).await?;
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].seq, env.seq);
    match &loaded[0].event {
        Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, b64),
        other => panic!("unexpected event: {other:?}"),
    }

    // 模拟未提交孤儿：在无人持有守卫且 DB 无引用时，清理必须正常删除文件。
    let orphan_raw = vec![0x89, b'P', b'N', b'G', 4, 4, 4, 4, 4, 4];
    let orphan_event = Event::UserMessage {
        text: "孤儿".into(),
        images: vec![ImageAttachment {
            name: "orphan.png".into(),
            mime_type: "image/png".into(),
            data_base64: STANDARD.encode(&orphan_raw),
        }],
    };
    let mut prep_orphan = encode_for_storage(
        &store.pool,
        &store.blob_tracker,
        Some(&att_dir),
        orphan_event,
    )
    .await?;
    let orphan_created = std::mem::take(&mut prep_orphan.created_blobs);
    let orphan_path = orphan_created[0].1.clone();
    drop(prep_orphan);
    cleanup_unreferenced_blobs(&store.pool, &store.blob_tracker, &orphan_created).await;
    assert!(
        !orphan_path.exists(),
        "无活跃引用且未入库的孤儿文件应被回收"
    );

    drop(store);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn commit_gen_blocks_toctou_and_isolates_store_instances()
-> Result<(), Box<dyn std::error::Error>> {
    let dir1 = std::env::temp_dir().join(format!("mesh-att-toctou1-{}", uuid::Uuid::new_v4()));
    let dir2 = std::env::temp_dir().join(format!("mesh-att-toctou2-{}", uuid::Uuid::new_v4()));
    let store1 = SqliteStore::open(&dir1).await?;
    let store2 = SqliteStore::open(&dir2).await?;
    let att1 = dir1.join("attachments");
    let att2 = dir2.join("attachments");
    let raw = vec![0x89, b'P', b'N', b'G', 11, 22, 33, 44, 55, 66];
    let digest = hex::encode(Sha256::digest(&raw));
    let b64 = STANDARD.encode(&raw);
    let make_event = || Event::UserMessage {
        text: "toctou".into(),
        images: vec![ImageAttachment {
            name: "live.png".into(),
            mime_type: "image/png".into(),
            data_base64: b64.clone(),
        }],
    };

    // 1. 复现查库—提交—释放守卫—删文件 TOCTOU：清理方在事务 B 提交前采样 seen_gen，
    // 随后事务 B 提交并释放守卫使 in_flight 归零，但 commit_gen 已递增，删文件必须跳过。
    let prep_b = encode_for_storage(
        &store1.pool,
        &store1.blob_tracker,
        Some(&att1),
        make_event(),
    )
    .await?;
    let live_path = prep_b.created_blobs[0].1.clone();
    let seen_gen = store1.blob_tracker.commit_gen();
    let _env =
        crate::storage::sqlite::codec::insert_prepared_event(&store1.pool, Some("s-t"), prep_b)
            .await?;
    // prep_b 已消费并释放守卫，此时 in_flight == 0，但 commit_gen != seen_gen。
    assert!(
        !remove_blob_if_inactive(&store1.blob_tracker, &digest, &live_path, seen_gen)?,
        "代际已推进时绝不可误删并发刚提交的活图"
    );
    assert!(live_path.is_file());

    // 2. 多 SqliteStore 实例间 BlobTracker 互相隔离：store1 持在途守卫不得阻塞 store2 清理同摘要孤儿。
    let _hold_in_store1 = store1.blob_tracker.acquire(digest.clone());
    let mut orphan2 = encode_for_storage(
        &store2.pool,
        &store2.blob_tracker,
        Some(&att2),
        make_event(),
    )
    .await?;
    let created2 = std::mem::take(&mut orphan2.created_blobs);
    let path2 = created2[0].1.clone();
    drop(orphan2);
    cleanup_unreferenced_blobs(&store2.pool, &store2.blob_tracker, &created2).await;
    assert!(!path2.exists(), "独立实例的孤儿清理不应被其他实例阻塞");
    assert!(
        path2.parent().is_some_and(Path::is_dir),
        "运行期回滚清理不应删除分桶目录，避免并发 ENOENT"
    );

    // 3. externalize_for_storage 中途失败走 cleanup_unreferenced_blobs：未入库的首图自动清理，不裸删已入库活图。
    let img_ok = vec![0x89, b'P', b'N', b'G', 1, 3, 5, 7, 9, 11];
    let img_fail = vec![0x89, b'P', b'N', b'G', 2, 4, 6, 8, 10, 12];
    let ok_digest = hex::encode(Sha256::digest(&img_ok));
    let fail_digest = hex::encode(Sha256::digest(&img_fail));
    // 用普通文件占住 img_fail 的两字符分桶目录，确定性触发第二张图落盘失败。
    fs::create_dir_all(&att2)?;
    fs::write(att2.join(&fail_digest[..2]), b"blocker")?;
    let partial_event = Event::UserMessage {
        text: "partial-fail".into(),
        images: vec![
            ImageAttachment {
                name: "ok.png".into(),
                mime_type: "image/png".into(),
                data_base64: STANDARD.encode(&img_ok),
            },
            ImageAttachment {
                name: "fail.png".into(),
                mime_type: "image/png".into(),
                data_base64: STANDARD.encode(&img_fail),
            },
        ],
    };
    let err = encode_for_storage(
        &store2.pool,
        &store2.blob_tracker,
        Some(&att2),
        partial_event,
    )
    .await;
    assert!(err.is_err());
    assert!(
        !blob_path(&att2, &ok_digest).unwrap().exists(),
        "中途失败时未入库的前序新建附件应经 cleanup_unreferenced_blobs 回收"
    );

    drop(_hold_in_store1);
    drop(store1);
    drop(store2);
    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
    Ok(())
}
