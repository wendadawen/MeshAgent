//! 会话图片附件外置存储：将 `events.payload_json` 中的 base64 图片按 SHA-256 落盘至 `<data_dir>/attachments/`，
//! 数据库内仅保留紧凑引用，兼顾读取旧库内联 base64 的完全向后兼容与一次性存量瘦身迁移。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{Event, ImageAttachment};
use sha2::{Digest, Sha256};
use sqlx::{Connection, SqliteConnection};
use tracing::{info, warn};

use crate::storage::secrets::ensure_private_dir;
use crate::storage::sqlite::codec::{codec_err, query_err};
use crate::storage::traits::StoreError;

const BLOB_REF_PREFIX: &str = "mesh-blob:sha256:";
const MIGRATED_META_KEY: &str = "attachments_migrated_v1";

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
        return Err(StoreError::Init("生成附件摘要路径失败".into()));
    };
    if path.is_file() {
        return Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"));
    }
    ensure_private_dir(attachments_dir)?;
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(raw)?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        if path.is_file() {
            return Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"));
        }
        return Err(StoreError::Init(format!("写入附件文件失败: {err}")));
    }
    Ok(format!("{BLOB_REF_PREFIX}{hex_digest}"))
}

fn has_inline_images(event: &Event) -> bool {
    let needs = |imgs: &[ImageAttachment]| {
        imgs.iter()
            .any(|img| !img.data_base64.is_empty() && !img.data_base64.starts_with(BLOB_REF_PREFIX))
    };
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => needs(images),
        Event::QueueUpdated { queue } => queue.iter().any(|item| needs(&item.images)),
        _ => false,
    }
}

fn has_blob_refs(event: &Event) -> bool {
    let has = |imgs: &[ImageAttachment]| {
        imgs.iter()
            .any(|img| img.data_base64.starts_with(BLOB_REF_PREFIX))
    };
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => has(images),
        Event::QueueUpdated { queue } => queue.iter().any(|item| has(&item.images)),
        _ => false,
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
            warn!("跳过格式非法的图片附件引用");
            img.data_base64.clear();
            continue;
        };
        match fs::read(&path) {
            Ok(bytes) => {
                img.data_base64 = STANDARD.encode(bytes);
            }
            Err(err) => {
                warn!(path = %path.display(), "读取外置图片附件失败，已降级为空: {err}");
                img.data_base64.clear();
            }
        }
    }
}

/// 落盘前将事件中的内联 base64 图片外置为内容寻址文件，返回仅供写入数据库的精简副本；
/// 若事件不含图片或当前为内存库则返回 `Ok(None)`（零克隆）。
pub(super) fn externalize_for_storage(
    attachments_dir: Option<&Path>,
    event: &Event,
) -> Result<Option<Event>, StoreError> {
    let Some(dir) = attachments_dir else {
        return Ok(None);
    };
    if !has_inline_images(event) {
        return Ok(None);
    }
    let mut cloned = event.clone();
    let changed = match &mut cloned {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            externalize_slice(dir, images)?
        }
        Event::QueueUpdated { queue } => {
            let mut any = false;
            for item in queue {
                if externalize_slice(dir, &mut item.images)? {
                    any = true;
                }
            }
            any
        }
        _ => false,
    };
    Ok(changed.then_some(cloned))
}

/// 读出历史事件后还原外置图片引用为协议要求的标准 base64（旧库内联 base64 原样透传）。
pub(super) fn hydrate_event(attachments_dir: Option<&Path>, event: &mut Event) {
    let Some(dir) = attachments_dir else {
        return;
    };
    if !has_blob_refs(event) {
        return;
    }
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            hydrate_slice(dir, images);
        }
        Event::QueueUpdated { queue } => {
            for item in queue {
                hydrate_slice(dir, &mut item.images);
            }
        }
        _ => {}
    }
}

/// 首次打开存量磁盘库时一次性将旧内联图片事件迁移为外置文件引用（复用初始化单连接，不额外占用连接池 FD）。
pub(super) async fn migrate_inline_images_once(
    conn: &mut SqliteConnection,
    attachments_dir: &Path,
) -> Result<usize, StoreError> {
    let done: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?")
        .bind(MIGRATED_META_KEY)
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_err)?;
    if done.as_ref().is_some_and(|(v,)| v == "1") {
        return Ok(0);
    }

    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, payload_json FROM events \
         WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
           AND length(payload_json) > 512 \
         ORDER BY seq ASC",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(query_err)?;

    let mut updates: Vec<(i64, String)> = Vec::new();
    for (seq, payload) in rows {
        let Ok(event) = serde_json::from_str::<Event>(&payload) else {
            continue;
        };
        if let Some(slim) = externalize_for_storage(Some(attachments_dir), &event)? {
            let encoded = serde_json::to_string(&slim).map_err(codec_err)?;
            updates.push((seq, encoded));
        }
    }

    let count = updates.len();
    let mut tx = conn
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (seq, encoded) in updates {
        sqlx::query("UPDATE events SET payload_json = ? WHERE seq = ?")
            .bind(encoded)
            .bind(seq)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
    }
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, '1') \
         ON CONFLICT(key) DO UPDATE SET value = '1'",
    )
    .bind(MIGRATED_META_KEY)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    if count > 0 {
        info!(migrated_events = count, "已完成存量内联图片外置迁移");
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SqliteStore;
    use crate::storage::traits::Store;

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
}
