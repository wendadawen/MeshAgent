//! 会话图片附件外置存储：将 `events.payload_json` 中的 base64 图片按 SHA-256 落盘至 `<data_dir>/attachments/`，
//! 数据库内仅保留紧凑引用。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{Event, EventEnvelope, ImageAttachment};
use sqlx::SqlitePool;
use tracing::warn;

use crate::fs_util::{ensure_private_dir, write_private_atomic_mkdir};
use crate::storage::StoreError;
use crate::storage::sqlite::codec::{codec_err, event_type_name, query_err};
use crate::storage::sqlite::fs_err;

const BLOB_REF_PREFIX: &str = "mesh-blob:sha256:";

#[derive(Default)]
struct BlobTrackerState {
    in_flight: HashMap<String, usize>,
    commit_gen: u64,
}

/// `SqliteStore` 实例私有在途附件追踪器：记录在途引用计数与提交/释放代际 `commit_gen`。
/// 仅在微秒级内存更新及“校验无在途且代际未变再删文件”窗口持锁，严禁持锁执行 SQL。
#[derive(Clone, Default)]
pub(super) struct BlobTracker(Arc<Mutex<BlobTrackerState>>);

impl BlobTracker {
    pub(super) fn commit_gen(&self) -> u64 {
        crate::util::lock_unpoisoned(&self.0).commit_gen
    }

    fn acquire(&self, digest: String) -> BlobRefGuard {
        let mut state = crate::util::lock_unpoisoned(&self.0);
        *state.in_flight.entry(digest.clone()).or_insert(0) += 1;
        BlobRefGuard {
            tracker: self.clone(),
            digest,
        }
    }
}

/// 在途附件 RAII 守卫：从 `store_blob` 检查文件存在前起持有计数，直至事务提交完成或回滚清理前释放。
pub(super) struct BlobRefGuard {
    tracker: BlobTracker,
    digest: String,
}

impl Drop for BlobRefGuard {
    fn drop(&mut self) {
        let mut state = crate::util::lock_unpoisoned(&self.tracker.0);
        state.commit_gen = state.commit_gen.wrapping_add(1);
        if let Some(count) = state.in_flight.get_mut(&self.digest) {
            if *count <= 1 {
                state.in_flight.remove(&self.digest);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 在同一把锁下校验 `in_flight == 0 && commit_gen == seen_gen` 后再删除磁盘文件，
/// 彻底封堵“查库—并发提交—释放守卫—删文件”TOCTOU 竞态。
fn remove_blob_if_inactive(
    tracker: &BlobTracker,
    digest: &str,
    path: &Path,
    seen_gen: u64,
) -> Result<bool, std::io::Error> {
    let state = crate::util::lock_unpoisoned(&tracker.0);
    if state.commit_gen != seen_gen || state.in_flight.get(digest).copied().unwrap_or(0) > 0 {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// 本次新建的外置附件记录：`(blob_ref, 磁盘路径)`。
pub(super) type CreatedBlob = (String, PathBuf);

/// 事务前预编码好的持久化事件（含本次新建的附件路径及全部引用的在途守卫）。
pub(super) struct PreparedEvent {
    pub(super) event: Event,
    pub(super) event_type: &'static str,
    pub(super) payload: String,
    pub(super) created_blobs: Vec<CreatedBlob>,
    pub(super) blob_guards: Vec<BlobRefGuard>,
}

fn is_hex_digest(hex_digest: &str) -> bool {
    hex_digest.len() == 64
        && hex_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn blob_path(attachments_dir: &Path, hex_digest: &str) -> Option<PathBuf> {
    if !is_hex_digest(hex_digest) {
        return None;
    }
    Some(
        attachments_dir
            .join(&hex_digest[..2])
            .join(format!("{hex_digest}.bin")),
    )
}

fn store_blob(
    tracker: &BlobTracker,
    attachments_dir: &Path,
    raw: &[u8],
) -> Result<(String, Option<PathBuf>, BlobRefGuard), StoreError> {
    let hex_digest = crate::util::sha256_hex(raw);
    let Some(path) = blob_path(attachments_dir, &hex_digest) else {
        return Err(StoreError::Query("生成附件摘要路径失败".into()));
    };
    let blob_ref = format!("{BLOB_REF_PREFIX}{hex_digest}");
    // 必须在检查 path.is_file() 之前登记活跃计数，封堵清理与复用的检查-删除竞态。
    let guard = tracker.acquire(hex_digest);
    if path.is_file() {
        return Ok((blob_ref, None, guard));
    }
    ensure_private_dir(attachments_dir).map_err(fs_err)?;
    // 若与启动期空桶回收等路径并发撞上 NotFound，允许重试一次重建桶目录。
    let write_res = match write_private_atomic_mkdir(&path, raw) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if path.is_file() {
                return Ok((blob_ref, None, guard));
            }
            write_private_atomic_mkdir(&path, raw)
        }
        other => other,
    };
    if let Err(err) = write_res {
        if path.is_file() {
            return Ok((blob_ref, None, guard));
        }
        return Err(fs_err(err));
    }
    Ok((blob_ref, Some(path), guard))
}

fn event_has_image(event: &Event, pred: impl Fn(&ImageAttachment) -> bool) -> bool {
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            images.iter().any(&pred)
        }
        Event::QueueUpdated { queue, .. } => queue.iter().any(|item| item.images.iter().any(&pred)),
        _ => false,
    }
}

fn visit_event_images_mut<E>(
    event: &mut Event,
    mut f: impl FnMut(&mut [ImageAttachment]) -> Result<bool, E>,
) -> Result<bool, E> {
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => f(images),
        Event::QueueUpdated { queue, .. } => {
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
    tracker: &BlobTracker,
    attachments_dir: &Path,
    imgs: &mut [ImageAttachment],
    created: &mut Vec<CreatedBlob>,
    guards: &mut Vec<BlobRefGuard>,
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
        let (blob_ref, created_path, guard) = store_blob(tracker, attachments_dir, &raw)?;
        guards.push(guard);
        if let Some(path) = created_path {
            created.push((blob_ref.clone(), path));
        }
        img.data_base64 = blob_ref;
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

/// 文件落盘、摘要与大块 Base64 转码在开启 SQLite 写事务前完成，普通文字流不切换线程。
pub(super) async fn encode_for_storage(
    pool: &SqlitePool,
    tracker: &BlobTracker,
    dir: Option<&Path>,
    event: Event,
) -> Result<PreparedEvent, StoreError> {
    let Some(event_type) = event_type_name(&event) else {
        return Err(StoreError::Codec("瞬态工作区事件禁止写入持久事件流".into()));
    };
    if let Some(dir) = dir
        && has_inline_image(&event)
    {
        let dir = dir.to_owned();
        let tracker_bg = tracker.clone();
        let res = tokio::task::spawn_blocking(move || {
            let ext = externalize_for_storage(&tracker_bg, &dir, &event)?;
            match serde_json::to_string(ext.slim.as_ref().unwrap_or(&event)) {
                Ok(payload) => Ok(PreparedEvent {
                    event,
                    event_type,
                    payload,
                    created_blobs: ext.created_blobs,
                    blob_guards: ext.blob_guards,
                }),
                Err(err) => {
                    drop(ext.blob_guards);
                    Err((codec_err(err), ext.created_blobs))
                }
            }
        })
        .await
        .map_err(|err| StoreError::Query(format!("写入图片附件失败：{err}")))?;
        return match res {
            Ok(prepared) => Ok(prepared),
            Err((err, created)) => {
                cleanup_unreferenced_blobs(pool, tracker, &created).await;
                Err(err)
            }
        };
    }
    let payload = serde_json::to_string(&event).map_err(codec_err)?;
    Ok(PreparedEvent {
        event,
        event_type,
        payload,
        created_blobs: Vec::new(),
        blob_guards: Vec::new(),
    })
}

/// 写事务失败回滚后，回收本次新落盘且数据库中无任何已提交引用的附件文件。
pub(super) async fn cleanup_unreferenced_blobs(
    pool: &SqlitePool,
    tracker: &BlobTracker,
    blobs: &[CreatedBlob],
) {
    if blobs.is_empty() {
        return;
    }
    // 必须在查 SQLite 之前采样代际，若此后有并发事务提交并释放守卫，删文件前将因代际变化而跳过。
    let seen_gen = tracker.commit_gen();
    let mut seen = HashSet::with_capacity(blobs.len());
    let mut to_remove = Vec::new();
    for (blob_ref, path) in blobs {
        if !seen.insert(blob_ref.as_str()) {
            continue;
        }
        let referenced: Result<bool, _> = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM events \
             WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
             AND instr(payload_json, ?) > 0)",
        )
        .bind(blob_ref)
        .fetch_one(pool)
        .await;
        if matches!(referenced, Ok(false))
            && let Some(digest) = blob_ref.strip_prefix(BLOB_REF_PREFIX)
        {
            to_remove.push((digest.to_owned(), path.clone()));
        }
    }
    if to_remove.is_empty() {
        return;
    }
    let tracker_bg = tracker.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for (digest, path) in to_remove {
            match remove_blob_if_inactive(&tracker_bg, &digest, &path, seen_gen) {
                Ok(true) | Ok(false) => {}
                Err(err) => warn!(path = %path.display(), "回滚清理外置附件失败: {err}"),
            }
        }
    })
    .await;
}

fn collect_blob_digests(payload: &str, out: &mut HashSet<String>) {
    for (idx, _) in payload.match_indices(BLOB_REF_PREFIX) {
        let rest = &payload[idx + BLOB_REF_PREFIX.len()..];
        if let Some(digest) = rest.get(..64)
            && is_hex_digest(digest)
        {
            out.insert(digest.to_owned());
        }
    }
}

/// 扫描并删除磁盘中不再被任何已提交事件引用的孤儿附件（跳过软链），返回删除文件数。
pub(super) async fn prune_orphan_blobs(
    pool: &SqlitePool,
    tracker: &BlobTracker,
    attachments_dir: &Path,
) -> Result<usize, StoreError> {
    if !attachments_dir.exists() {
        return Ok(0);
    }
    let seen_gen = tracker.commit_gen();
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT payload_json FROM events \
         WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
         AND instr(payload_json, ?) > 0",
    )
    .bind(BLOB_REF_PREFIX)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    let mut referenced = HashSet::new();
    for payload in &payloads {
        collect_blob_digests(payload, &mut referenced);
    }
    let root = attachments_dir.to_owned();
    let tracker_bg = tracker.clone();
    tokio::task::spawn_blocking(move || {
        prune_orphan_blobs_sync(&tracker_bg, &root, &referenced, seen_gen)
    })
    .await
    .map_err(|err| StoreError::Query(format!("清理孤儿附件失败：{err}")))?
}

fn prune_orphan_blobs_sync(
    tracker: &BlobTracker,
    root: &Path,
    referenced: &HashSet<String>,
    seen_gen: u64,
) -> Result<usize, StoreError> {
    let mut removed = 0usize;
    let buckets = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(StoreError::Query(format!("读取附件目录失败：{err}"))),
    };
    for bucket in buckets.flatten() {
        let bucket_path = bucket.path();
        let Ok(meta) = fs::symlink_metadata(&bucket_path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&bucket_path) else {
            continue;
        };
        for entry in files.flatten() {
            let file_path = entry.path();
            let Ok(fmeta) = fs::symlink_metadata(&file_path) else {
                continue;
            };
            if !fmeta.file_type().is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(digest) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".bin"))
                .filter(|d| is_hex_digest(d))
            else {
                continue;
            };
            if !referenced.contains(digest) {
                match remove_blob_if_inactive(tracker, digest, &file_path, seen_gen) {
                    Ok(true) => removed += 1,
                    Ok(false) => {}
                    Err(err) => warn!(path = %file_path.display(), "删除孤儿附件失败: {err}"),
                }
            }
        }
        let _ = fs::remove_dir(&bucket_path);
    }
    Ok(removed)
}

pub(super) fn has_blob(event: &Event) -> bool {
    event_has_image(event, |img| img.data_base64.starts_with(BLOB_REF_PREFIX))
}

struct ExternalizedEvent {
    slim: Option<Event>,
    created_blobs: Vec<CreatedBlob>,
    blob_guards: Vec<BlobRefGuard>,
}

/// 落盘前将事件中的内联 base64 图片外置为内容寻址文件，返回精简副本、新建路径与在途引用守卫；
/// 中途失败时绝不裸删盘，仅释放守卫并把已新建列表交回异步调用方走 `cleanup_unreferenced_blobs`。
fn externalize_for_storage(
    tracker: &BlobTracker,
    dir: &Path,
    event: &Event,
) -> Result<ExternalizedEvent, (StoreError, Vec<CreatedBlob>)> {
    if !has_inline_image(event) {
        return Ok(ExternalizedEvent {
            slim: None,
            created_blobs: Vec::new(),
            blob_guards: Vec::new(),
        });
    }
    let mut cloned = event.clone();
    let mut created = Vec::new();
    let mut guards = Vec::new();
    let changed = match visit_event_images_mut(&mut cloned, |imgs| {
        externalize_slice(tracker, dir, imgs, &mut created, &mut guards)
    }) {
        Ok(changed) => changed,
        Err(err) => {
            drop(guards);
            return Err((err, created));
        }
    };
    Ok(ExternalizedEvent {
        slim: changed.then_some(cloned),
        created_blobs: created,
        blob_guards: guards,
    })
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
        if let Some(dir) = dir {
            let mut add_image_bytes = |image: &mesh_protocol::ImageAttachment| {
                let Some(digest) = image.data_base64.strip_prefix(BLOB_REF_PREFIX) else {
                    return;
                };
                // Base64 只含无需 JSON 转义的 ASCII，缺图与 hydrate_slice 一样按空串处理。
                let len = blob_path(dir, digest)
                    .and_then(|p| fs::metadata(p).ok())
                    .map_or(0, |m| m.len().div_ceil(3).saturating_mul(4));
                bytes.0 = bytes
                    .0
                    .saturating_sub(image.data_base64.len())
                    .saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            };
            match &event.event {
                Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
                    for image in images {
                        add_image_bytes(image);
                    }
                }
                Event::QueueUpdated { queue, .. } => {
                    for image in queue.iter().flat_map(|msg| &msg.images) {
                        add_image_bytes(image);
                    }
                }
                _ => {}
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

#[cfg(test)]
#[path = "attachments_tests.rs"]
mod tests;
