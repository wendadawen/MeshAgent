//! 会话图片附件外置存储：将 `events.payload_json` 中的 base64 图片按 SHA-256 落盘至 `<data_dir>/attachments/`，
//! 数据库内仅保留紧凑引用，兼顾读取旧库内联 base64 的完全向后兼容与一次性存量瘦身迁移。

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{Event, EventEnvelope, ImageAttachment};
use sha2::{Digest, Sha256};
use sqlx::{Connection, SqliteConnection};
use tracing::{info, warn};

use crate::storage::secrets::{ensure_private_dir, write_private_atomic};
use crate::storage::sqlite::codec::{codec_err, query_err};
use crate::storage::traits::StoreError;

const BLOB_REF_PREFIX: &str = "mesh-blob:sha256:";
const MIGRATED_META_KEY: &str = "attachments_migrated_v1";
/// 迁移进度游标：已处理完毕的最大事件 `seq`。
const MIGRATE_CURSOR_META_KEY: &str = "attachments_migrate_cursor_v1";

fn blob_path(attachments_dir: &Path, hex_digest: &str) -> Option<PathBuf> {
    if hex_digest.len() != 64
        || !hex_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some(
        attachments_dir
            .join(&hex_digest[..2])
            .join(format!("{hex_digest}.bin")),
    )
}

fn store_blob(attachments_dir: &Path, raw: &[u8]) -> Result<String, StoreError> {
    let hex_digest = hex::encode(Sha256::digest(raw));
    let Some(path) = blob_path(attachments_dir, &hex_digest) else {
        return Err(StoreError::Query("生成附件摘要路径失败".into()));
    };
    if path.is_file() {
        return Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"));
    }
    ensure_private_dir(attachments_dir)?;
    if let Err(err) = write_private_atomic(&path, raw) {
        if path.is_file() {
            return Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"));
        }
        return Err(err);
    }
    Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"))
}

fn event_has_image(event: &Event, pred: impl Fn(&ImageAttachment) -> bool) -> bool {
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            images.iter().any(&pred)
        }
        Event::QueueUpdated { queue } => queue.iter().any(|item| item.images.iter().any(&pred)),
        _ => false,
    }
}

fn visit_event_images_mut<E>(
    event: &mut Event,
    mut f: impl FnMut(&mut [ImageAttachment]) -> Result<bool, E>,
) -> Result<bool, E> {
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => f(images),
        Event::QueueUpdated { queue } => {
            let mut changed = false;
            for item in queue {
                if f(&mut item.images)? {
                    changed = true;
                }
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

fn externalize_slice(
    attachments_dir: &Path,
    imgs: &mut [ImageAttachment],
) -> Result<bool, StoreError> {
    let mut changed = false;
    for img in imgs {
        if img.data_base64.is_empty() || img.data_base64.starts_with(BLOB_REF_PREFIX) {
            continue;
        }
        let Ok(raw) = STANDARD.decode(img.data_base64.trim()) else {
            // 非标准 base64（如单测合成短串）保留内联，不阻断写入。
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        img.data_base64 = store_blob(attachments_dir, &raw)?;
        changed = true;
    }
    Ok(changed)
}

fn hydrate_slice(attachments_dir: &Path, imgs: &mut [ImageAttachment]) {
    for img in imgs {
        let Some(digest) = img.data_base64.strip_prefix(BLOB_REF_PREFIX) else {
            continue;
        };
        let Some(path) = blob_path(attachments_dir, digest) else {
            warn!(digest, "跳过格式非法的图片附件引用");
            img.data_base64.clear();
            continue;
        };
        match fs::read(&path) {
            Ok(bytes) => {
                img.data_base64 = STANDARD.encode(bytes);
            }
            Err(err) => {
                // 外置文件缺失/不可读：显式清空 data_base64 标记“图片丢失”，不伪造有效图片内容。
                warn!(path = %path.display(), "读取外置图片附件失败，已标记为缺失（空数据）: {err}");
                img.data_base64.clear();
            }
        }
    }
}

fn has_inline_image(event: &Event) -> bool {
    event_has_image(event, |img| {
        !img.data_base64.is_empty() && !img.data_base64.starts_with(BLOB_REF_PREFIX)
    })
}

/// 文件落盘、摘要与大块 Base64 转码不占用 Tokio 工作线程。普通文字流不切换线程。
pub(super) async fn encode_for_storage(
    dir: Option<&Path>,
    event: Event,
) -> Result<(Event, String), StoreError> {
    if let Some(dir) = dir
        && has_inline_image(&event)
    {
        let dir = dir.to_owned();
        return tokio::task::spawn_blocking(move || {
            let slim = externalize_for_storage(&dir, &event)?;
            let payload =
                serde_json::to_string(slim.as_ref().unwrap_or(&event)).map_err(codec_err)?;
            Ok((event, payload))
        })
        .await
        .map_err(|err| StoreError::Query(format!("写入图片附件失败：{err}")))?;
    }
    let payload = serde_json::to_string(&event).map_err(codec_err)?;
    Ok((event, payload))
}

pub(super) fn has_blob(event: &Event) -> bool {
    event_has_image(event, |img| img.data_base64.starts_with(BLOB_REF_PREFIX))
}

/// 落盘前将事件中的内联 base64 图片外置为内容寻址文件，返回仅供写入数据库的精简副本。
fn externalize_for_storage(dir: &Path, event: &Event) -> Result<Option<Event>, StoreError> {
    if !has_inline_image(event) {
        return Ok(None);
    }
    let mut cloned = event.clone();
    let changed = visit_event_images_mut(&mut cloned, |imgs| externalize_slice(dir, imgs))?;
    Ok(changed.then_some(cloned))
}

/// 读出历史事件后还原外置图片引用为协议要求的标准 base64（旧库内联 base64 原样透传）。
pub(super) fn hydrate_event(attachments_dir: Option<&Path>, event: &mut Event) {
    let Some(dir) = attachments_dir else {
        return;
    };
    if !has_blob(event) {
        return;
    }
    let _ = visit_event_images_mut::<std::convert::Infallible>(event, |imgs| {
        hydrate_slice(dir, imgs);
        Ok(false)
    });
}

/// 直接统计 JSON 编码字节，不为内联图片再分配一份缓冲。至少保留最新事件以便游标推进。
fn trim_history_bytes(
    dir: Option<&Path>,
    events: &mut Vec<EventEnvelope>,
    budget: usize,
) -> Result<bool, StoreError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Counter(2); // 数组方括号
    for (idx, event) in events.iter().enumerate().rev() {
        let newest = idx + 1 == events.len();
        bytes.0 += usize::from(!newest);
        serde_json::to_writer(&mut bytes, event)
            .map_err(|err| StoreError::Codec(format!("历史事件编码失败：{err}")))?;
        if let Some(dir) = dir
            && let Event::UserMessage { images, .. } | Event::UserSteered { images, .. } =
                &event.event
        {
            for image in images {
                let Some(digest) = image.data_base64.strip_prefix(BLOB_REF_PREFIX) else {
                    continue;
                };
                // Base64 只含无需 JSON 转义的 ASCII，缺图与 hydrate_slice 一样按空串处理。
                let len = blob_path(dir, digest)
                    .and_then(|p| fs::metadata(p).ok())
                    .map_or(0, |m| m.len().div_ceil(3).saturating_mul(4));
                bytes.0 = bytes
                    .0
                    .saturating_sub(image.data_base64.len())
                    .saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            }
        }
        if bytes.0 > budget {
            let cut = idx + usize::from(!newest);
            events.drain(..cut);
            return Ok(cut > 0);
        }
    }
    Ok(false)
}

/// 已按逻辑回合截取候选页，只有最终需要下发的事件才回读图片。
pub(super) fn finish_history(
    dir: Option<&Path>,
    mut events: Vec<EventEnvelope>,
    budget: usize,
) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
    let trimmed = trim_history_bytes(dir, &mut events, budget)?;
    for env in &mut events {
        hydrate_event(dir, &mut env.event);
    }
    Ok((events, trimmed))
}

/// 每批迁移的事件数；批间提交并持久化进度，避免超大库一次性占用长事务与内存。
const MIGRATE_BATCH_SIZE: i64 = 200;

async fn read_meta(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>, StoreError> {
    sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_err)
}

/// 首次打开存量磁盘库时将旧内联图片事件分批迁移为外置文件引用（复用初始化单连接，不额外占用连接池 FD）。
/// 每批在独立事务内提交并把已处理的最大 `seq` 写入 `meta` 游标，中断后从游标继续；全部完成后写完成标记并清除游标。
pub(super) async fn migrate_inline_images_once(
    conn: &mut SqliteConnection,
    attachments_dir: &Path,
) -> Result<usize, StoreError> {
    if read_meta(conn, MIGRATED_META_KEY).await?.as_deref() == Some("1") {
        return Ok(0);
    }
    let mut cursor: i64 = read_meta(conn, MIGRATE_CURSOR_META_KEY)
        .await?
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let mut migrated = 0;
    loop {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT seq, payload_json FROM events \
             WHERE seq > ? AND event_type IN ('user_message', 'user_steered', 'queue_updated') \
               AND length(payload_json) > 512 \
             ORDER BY seq ASC LIMIT ?",
        )
        .bind(cursor)
        .bind(MIGRATE_BATCH_SIZE)
        .fetch_all(&mut *conn)
        .await
        .map_err(query_err)?;
        let last = rows.last().map(|row| row.0);
        let dir = attachments_dir.to_owned();
        let updates = tokio::task::spawn_blocking(move || {
            let mut updates: Vec<(i64, String)> = Vec::new();
            for (seq, payload) in rows {
                let Ok(event) = serde_json::from_str::<Event>(&payload) else {
                    continue;
                };
                if let Some(slim) = externalize_for_storage(&dir, &event)? {
                    updates.push((seq, serde_json::to_string(&slim).map_err(codec_err)?));
                }
            }
            Ok::<_, StoreError>(updates)
        })
        .await
        .map_err(|err| StoreError::Query(format!("迁移图片附件失败：{err}")))??;
        let mut tx = conn
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        for (seq, encoded) in &updates {
            sqlx::query("UPDATE events SET payload_json = ? WHERE seq = ?")
                .bind(encoded)
                .bind(seq)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        let (key, value) = match last {
            Some(seq) => (MIGRATE_CURSOR_META_KEY, seq.to_string()),
            None => (MIGRATED_META_KEY, "1".to_owned()),
        };
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
        if last.is_none() {
            sqlx::query("DELETE FROM meta WHERE key = ?")
                .bind(MIGRATE_CURSOR_META_KEY)
                .execute(&mut *tx)
                .await
                .map_err(query_err)?;
        }
        tx.commit().await.map_err(query_err)?;
        migrated += updates.len();
        match last {
            Some(seq) => cursor = seq,
            None => break,
        }
    }
    if migrated > 0 {
        info!(migrated_events = migrated, "已完成存量内联图片外置迁移");
    }
    Ok(migrated)
}

#[cfg(test)]
mod tests {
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
    async fn externalizes_new_images_and_hydrates_on_read_and_migrates_legacy_rows()
    -> Result<(), Box<dyn std::error::Error>> {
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
        let stored_json: String =
            sqlx::query_scalar("SELECT payload_json FROM events WHERE seq = ?")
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

        // 模拟旧库内联 base64 行：重置迁移标记、写回内联大串，再重新打开验证自动迁移。
        let big_b64 = STANDARD.encode(vec![42u8; 1024]);
        let inline_json = serde_json::to_string(&Event::UserMessage {
            text: "旧图".into(),
            images: vec![ImageAttachment {
                name: "old.png".into(),
                mime_type: "image/png".into(),
                data_base64: big_b64.clone(),
            }],
        })?;
        sqlx::query("INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', 'user_message', ?)")
            .bind(&inline_json)
            .execute(&store.pool)
            .await?;
        sqlx::query("DELETE FROM meta WHERE key = ?")
            .bind(MIGRATED_META_KEY)
            .execute(&store.pool)
            .await?;
        drop(store);

        let reopened = SqliteStore::open(&dir).await?;
        let after = reopened.list_session_events_before("s1", None, 10).await?;
        assert_eq!(after.len(), 2);
        match &after[1].event {
            Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, big_b64),
            other => panic!("unexpected migrated event: {other:?}"),
        }
        let migrated_raw: String =
            sqlx::query_scalar("SELECT payload_json FROM events ORDER BY seq DESC LIMIT 1")
                .fetch_one(&reopened.pool)
                .await?;
        assert!(migrated_raw.contains(BLOB_REF_PREFIX));
        assert!(!migrated_raw.contains(&big_b64));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    async fn insert_inline_rows(
        store: &SqliteStore,
        count: usize,
    ) -> Result<Vec<i64>, sqlx::Error> {
        let inline = serde_json::to_string(&Event::UserMessage {
            text: "旧图".into(),
            images: vec![ImageAttachment {
                name: "old.png".into(),
                mime_type: "image/png".into(),
                data_base64: STANDARD.encode(vec![7u8; 1024]),
            }],
        })
        .unwrap_or_default();
        let mut seqs = Vec::new();
        for _ in 0..count {
            let res = sqlx::query(
                "INSERT INTO events (ts, session_id, event_type, payload_json) \
                 VALUES (1, 's1', 'user_message', ?)",
            )
            .bind(&inline)
            .execute(&store.pool)
            .await?;
            seqs.push(res.last_insert_rowid());
        }
        Ok(seqs)
    }

    async fn inline_remaining(store: &SqliteStore) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE payload_json NOT LIKE '%mesh-blob:%'")
            .fetch_one(&store.pool)
            .await
    }

    #[tokio::test]
    async fn migration_runs_in_batches_and_resumes_from_persisted_cursor()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-att-batch-{}", uuid::Uuid::new_v4()));
        let store = SqliteStore::open(&dir).await?;
        let total = MIGRATE_BATCH_SIZE as usize * 2 + 5;
        let seqs = insert_inline_rows(&store, total).await?;
        sqlx::query("DELETE FROM meta WHERE key = ?")
            .bind(MIGRATED_META_KEY)
            .execute(&store.pool)
            .await?;

        // 模拟上次迁移在前 3 行之后中断：游标之前的行不应再被处理。
        let cursor = seqs[2];
        sqlx::query("INSERT INTO meta (key, value) VALUES (?, ?)")
            .bind(MIGRATE_CURSOR_META_KEY)
            .bind(cursor.to_string())
            .execute(&store.pool)
            .await?;
        let mut conn = store.pool.acquire().await?;
        let migrated = migrate_inline_images_once(&mut conn, &dir.join("attachments")).await?;
        drop(conn);
        assert_eq!(migrated, total - 3);
        assert_eq!(inline_remaining(&store).await?, 3);
        assert_eq!(
            store.get_meta(MIGRATED_META_KEY).await?.as_deref(),
            Some("1")
        );
        assert_eq!(store.get_meta(MIGRATE_CURSOR_META_KEY).await?, None);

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
}
