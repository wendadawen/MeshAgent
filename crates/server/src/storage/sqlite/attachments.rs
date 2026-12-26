//! 会话图片附件外置存储：将 `events.payload_json` 中的 base64 图片按 SHA-256 落盘至 `<data_dir>/attachments/`，
//! 数据库内仅保留紧凑引用。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{Event, EventEnvelope, ImageAttachment};
use sqlx::SqlitePool;
use tracing::warn;

use crate::fs_util::{ensure_private_dir, open_regular_readonly, write_private_atomic_mkdir};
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
        let mut s = crate::util::lock_unpoisoned(&self.tracker.0);
        s.commit_gen = s.commit_gen.wrapping_add(1);
        if let Some(c) = s.in_flight.get_mut(&self.digest) {
            if *c <= 1 {
                s.in_flight.remove(&self.digest);
            } else {
                *c -= 1;
            }
        }
    }
}

fn remove_blob_if_inactive(
    tracker: &BlobTracker,
    dir: &Path,
    digest: &str,
    path: &Path,
    seen_gen: u64,
) -> Result<bool, std::io::Error> {
    let s = crate::util::lock_unpoisoned(&tracker.0);
    if s.commit_gen != seen_gen || s.in_flight.get(digest).copied().unwrap_or(0) > 0 {
        return Ok(false);
    }
    if verify_blob_file(dir, path)?.is_none() {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) type CreatedBlob = (String, PathBuf);
pub(super) struct PreparedEvent {
    pub(super) event: Event,
    pub(super) event_type: &'static str,
    pub(super) payload: String,
    pub(super) created_blobs: Vec<CreatedBlob>,
    pub(super) blob_guards: Vec<BlobRefGuard>,
}

fn is_hex_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn blob_path(attachments_dir: &Path, hex_digest: &str) -> Option<PathBuf> {
    is_hex_digest(hex_digest).then(|| {
        attachments_dir
            .join(&hex_digest[..2])
            .join(format!("{hex_digest}.bin"))
    })
}

fn is_blob_ref(data_base64: &str) -> bool {
    data_base64.trim_start().starts_with(BLOB_REF_PREFIX)
}

fn strip_ascii_ws(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        std::borrow::Cow::Owned(raw.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

fn verify_real_dir_or_missing(dir: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("附件目录为软链或非目录: {}", dir.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn verify_blob_file(dir: &Path, path: &Path) -> std::io::Result<Option<u64>> {
    if !verify_real_dir_or_missing(dir)? {
        return Ok(None);
    }
    if let Some(b) = path.parent()
        && !verify_real_dir_or_missing(b)?
    {
        return Ok(None);
    }
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => Ok(Some(m.len())),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("附件路径为软链或非普通文件: {}", path.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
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
    // 必须在检查文件存在之前登记活跃计数，封堵清理与复用的检查-删除竞态。
    let guard = tracker.acquire(hex_digest);
    if verify_blob_file(attachments_dir, &path)
        .map_err(fs_err)?
        .is_some()
    {
        return Ok((blob_ref, None, guard));
    }
    ensure_private_dir(attachments_dir).map_err(fs_err)?;
    // 若与空桶回收并发撞上 NotFound，重试一次重建桶目录。
    for attempt in 0..2 {
        match write_private_atomic_mkdir(&path, raw) {
            Ok(()) => return Ok((blob_ref, Some(path), guard)),
            Err(err) => {
                if verify_blob_file(attachments_dir, &path)
                    .map_err(fs_err)?
                    .is_some()
                {
                    return Ok((blob_ref, None, guard));
                }
                if attempt == 0 && err.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(fs_err(err));
            }
        }
    }
    Ok((blob_ref, Some(path), guard))
}

pub(super) fn for_each_event_image(event: &Event, f: impl FnMut(&ImageAttachment)) {
    match event {
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            images.iter().for_each(f);
        }
        Event::QueueUpdated { queue, .. } => {
            queue.iter().flat_map(|item| &item.images).for_each(f);
        }
        _ => {}
    }
}

fn event_has_image(event: &Event, pred: impl Fn(&ImageAttachment) -> bool) -> bool {
    let mut found = false;
    for_each_event_image(event, |img| found = found || pred(img));
    found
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
        if is_blob_ref(&img.data_base64) {
            return Err(StoreError::Codec(
                "拒绝写入包含内部附件引用前缀的图片数据".into(),
            ));
        }
        let compact = strip_ascii_ws(&img.data_base64);
        if compact.is_empty() {
            continue;
        }
        // 拒绝非法 Base64（BUG-915），并兼容折行 Base64 避免绕过外置写爆 SQLite（BUG-333）。
        let raw = STANDARD
            .decode(compact.as_ref())
            .map_err(|_| StoreError::Codec("图片附件 Base64 编码无效".into()))?;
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

fn hydrate_slice_cached(
    attachments_dir: &Path,
    imgs: &mut [ImageAttachment],
    remaining: &mut HashMap<String, usize>,
    cache: &mut HashMap<String, String>,
) {
    for img in imgs {
        let Some(digest) = img.data_base64.strip_prefix(BLOB_REF_PREFIX) else {
            continue;
        };
        let Some(path) = blob_path(attachments_dir, digest) else {
            warn!(digest, "跳过格式非法的图片附件引用");
            img.data_base64.clear();
            continue;
        };
        let left = remaining.get_mut(digest).map_or(0, |n| {
            *n = n.saturating_sub(1);
            *n
        });
        let cached = if left == 0 {
            cache.remove(digest)
        } else {
            cache.get(digest).cloned()
        };
        if let Some(hit) = cached {
            img.data_base64 = hit;
            continue;
        }
        let cache_key = (left > 0).then(|| digest.to_owned());
        let bytes = verify_blob_file(attachments_dir, &path).and_then(|found| {
            found.ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "外置图片附件缺失")
            })?;
            let mut data = Vec::new();
            open_regular_readonly(&path)?.read_to_end(&mut data)?;
            Ok(data)
        });
        let encoded = match bytes {
            Ok(data) => STANDARD.encode(data),
            Err(err) => {
                // 外置文件缺失、不可读或为软链：显式清空 data_base64 标记“图片丢失”。
                warn!(path = %path.display(), "读取外置图片附件失败，已标记为缺失（空数据）: {err}");
                String::new()
            }
        };
        if let Some(key) = cache_key {
            cache.insert(key, encoded.clone());
        }
        img.data_base64 = encoded;
    }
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
    if event_has_image(&event, |img| is_blob_ref(&img.data_base64)) {
        return Err(StoreError::Codec(
            "拒绝写入包含内部附件引用前缀的图片数据".into(),
        ));
    }
    if let Some(dir) = dir
        && event_has_image(&event, |img| !img.data_base64.is_empty())
    {
        let (dir_bg, tracker_bg) = (dir.to_owned(), tracker.clone());
        let res = tokio::task::spawn_blocking(move || {
            let mut slim = event.clone();
            let (mut created, mut guards) = (Vec::new(), Vec::new());
            let changed = visit_event_images_mut(&mut slim, |imgs| {
                externalize_slice(&tracker_bg, &dir_bg, imgs, &mut created, &mut guards)
            });
            let target = match changed {
                Ok(true) => &slim,
                Ok(false) => &event,
                Err(err) => return Err((err, created)),
            };
            match serde_json::to_string(target) {
                Ok(payload) => Ok(PreparedEvent {
                    event,
                    event_type,
                    payload,
                    created_blobs: created,
                    blob_guards: guards,
                }),
                Err(err) => Err((codec_err(err), created)),
            }
        })
        .await
        .map_err(|err| StoreError::Query(format!("写入图片附件失败：{err}")))?;
        return match res {
            Ok(prepared) => Ok(prepared),
            Err((err, created)) => {
                cleanup_unreferenced_blobs(pool, tracker, Some(dir), &created).await;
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

/// 走 `idx_events_blob_refs` 部分索引单次查询库内全部仍被引用的附件摘要集合（仅解析 `images[*].data_base64`）。
async fn load_referenced_blob_digests(pool: &SqlitePool) -> Result<HashSet<String>, StoreError> {
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT payload_json FROM events \
         WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
           AND instr(payload_json, 'mesh-blob:sha256:') > 0",
    )
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    let mut referenced = HashSet::new();
    for payload in &payloads {
        // 仅从真实图片字段提取引用，避免正文中提及前缀永久钉死孤儿 Blob（BUG-920）。
        if let Ok(event) = serde_json::from_str::<Event>(payload) {
            for_each_event_image(&event, |img| {
                if let Some(d) = img.data_base64.trim_start().strip_prefix(BLOB_REF_PREFIX)
                    && is_hex_digest(d)
                {
                    referenced.insert(d.to_owned());
                }
            });
        }
    }
    Ok(referenced)
}

/// 写事务失败回滚后，通过单次部分索引查询回收本次新落盘且数据库中无任何已提交引用的附件文件。
pub(super) async fn cleanup_unreferenced_blobs(
    pool: &SqlitePool,
    tracker: &BlobTracker,
    attachments_dir: Option<&Path>,
    blobs: &[CreatedBlob],
) {
    let (Some(attachments_dir), false) = (attachments_dir, blobs.is_empty()) else {
        return;
    };
    // 必须在查 SQLite 之前采样代际，若此后有并发事务提交并释放守卫，删文件前将因代际变化而跳过。
    let seen_gen = tracker.commit_gen();
    let Ok(referenced) = load_referenced_blob_digests(pool).await else {
        return;
    };
    let mut seen = HashSet::with_capacity(blobs.len());
    let to_remove: Vec<(String, PathBuf)> = blobs
        .iter()
        .filter_map(|(blob_ref, path)| {
            let digest = blob_ref.strip_prefix(BLOB_REF_PREFIX)?;
            (seen.insert(digest) && !referenced.contains(digest))
                .then(|| (digest.to_owned(), path.clone()))
        })
        .collect();
    if to_remove.is_empty() {
        return;
    }
    let tracker_bg = tracker.clone();
    let dir_bg = attachments_dir.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        for (digest, path) in to_remove {
            if let Err(err) =
                remove_blob_if_inactive(&tracker_bg, &dir_bg, &digest, &path, seen_gen)
            {
                warn!(path = %path.display(), "回滚清理外置附件失败: {err}");
            }
        }
    })
    .await;
}

type DiskBlobs = (Vec<(String, PathBuf)>, Vec<PathBuf>, Vec<PathBuf>);

fn list_disk_blobs(root: &Path) -> Result<DiskBlobs, StoreError> {
    if !verify_real_dir_or_missing(root).map_err(fs_err)? {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let buckets = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new(), Vec::new()));
        }
        Err(err) => return Err(StoreError::Query(format!("读取附件目录失败：{err}"))),
    };
    let mut blobs = Vec::new();
    let mut tmps = Vec::new();
    let mut dirs = Vec::new();
    for bucket in buckets.flatten() {
        let bp = bucket.path();
        if !matches!(verify_real_dir_or_missing(&bp), Ok(true)) {
            continue;
        }
        let Ok(files) = fs::read_dir(&bp) else {
            continue;
        };
        dirs.push(bp);
        for entry in files.flatten() {
            let fp = entry.path();
            if !matches!(
                crate::fs_util::verify_regular_file_or_missing(&fp),
                Ok(true)
            ) {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                if let Some(d) = name.strip_suffix(".bin").filter(|d| is_hex_digest(d)) {
                    blobs.push((d.to_owned(), fp));
                } else if name.starts_with('.') && name.ends_with(".tmp") {
                    tmps.push(fp);
                }
            }
        }
    }
    Ok((blobs, tmps, dirs))
}

/// 扫描并删除磁盘中不再被引用的孤儿 `.bin` 与遗留 `.*.tmp` 临时文件（跳过软链），返回删除文件数。
pub(super) async fn prune_orphan_blobs(
    pool: &SqlitePool,
    tracker: &BlobTracker,
    attachments_dir: &Path,
) -> Result<usize, StoreError> {
    let root = attachments_dir.to_owned();
    let (disk_blobs, stale_tmps, bucket_dirs) =
        tokio::task::spawn_blocking(move || list_disk_blobs(&root))
            .await
            .map_err(|err| StoreError::Query(format!("检查附件目录失败：{err}")))??;
    if disk_blobs.is_empty() && stale_tmps.is_empty() {
        return Ok(0);
    }
    let seen_gen = tracker.commit_gen();
    let referenced = if disk_blobs.is_empty() {
        HashSet::new()
    } else {
        load_referenced_blob_digests(pool).await?
    };
    let tracker_bg = tracker.clone();
    let root_bg = attachments_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut removed = 0usize;
        for (digest, path) in disk_blobs
            .into_iter()
            .filter(|(d, _)| !referenced.contains(d))
        {
            match remove_blob_if_inactive(&tracker_bg, &root_bg, &digest, &path, seen_gen) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(err) => warn!(path = %path.display(), "删除孤儿附件失败: {err}"),
            }
        }
        // 仅在无在途写入且代际未变化时回收崩溃遗留的 `.*.tmp` 文件（BUG-338）。
        if !stale_tmps.is_empty() {
            let state = crate::util::lock_unpoisoned(&tracker_bg.0);
            if state.commit_gen == seen_gen && state.in_flight.is_empty() {
                for tmp in stale_tmps {
                    if matches!(verify_blob_file(&root_bg, &tmp), Ok(Some(_)))
                        && fs::remove_file(&tmp).is_ok()
                    {
                        removed += 1;
                    }
                }
            }
        }
        for dir in bucket_dirs {
            if matches!(verify_real_dir_or_missing(&root_bg), Ok(true))
                && matches!(verify_real_dir_or_missing(&dir), Ok(true))
            {
                let _ = fs::remove_dir(&dir);
            }
        }
        removed
    })
    .await
    .map_err(|err| StoreError::Query(format!("清理孤儿附件失败：{err}")))
}

pub(super) fn has_blob(event: &Event) -> bool {
    event_has_image(event, |img| img.data_base64.starts_with(BLOB_REF_PREFIX))
}

/// 批量还原整页历史事件中的外置图片引用：先统计摘要频次，仅对重复引用（>1）缓存并在末次命中移出，
/// 彻底消除唯一图与末次复用图的整图 `clone()` 峰值内存翻倍。
pub(super) fn hydrate_events(attachments_dir: Option<&Path>, events: &mut [EventEnvelope]) {
    let Some(dir) = attachments_dir else {
        return;
    };
    let mut remaining: HashMap<String, usize> = HashMap::new();
    for env in events.iter() {
        for_each_event_image(&env.event, |img| {
            if let Some(digest) = img.data_base64.strip_prefix(BLOB_REF_PREFIX)
                && is_hex_digest(digest)
            {
                *remaining.entry(digest.to_owned()).or_insert(0) += 1;
            }
        });
    }
    let mut cache = HashMap::new();
    for env in events {
        if !has_blob(&env.event) {
            continue;
        }
        let _ = visit_event_images_mut::<std::convert::Infallible>(&mut env.event, |imgs| {
            hydrate_slice_cached(dir, imgs, &mut remaining, &mut cache);
            Ok(false)
        });
    }
}

/// 返回外置附件引用还原后的预估 Base64 字节长度（拒绝软链，缺失/非法按 0 处理）。
pub(super) fn verified_blob_base64_len(dir: &Path, data_base64: &str) -> Option<usize> {
    let digest = data_base64.strip_prefix(BLOB_REF_PREFIX)?;
    let len = blob_path(dir, digest)
        .and_then(|p| verify_blob_file(dir, &p).ok().flatten())
        .map_or(0, |n| n.div_ceil(3).saturating_mul(4));
    Some(usize::try_from(len).unwrap_or(usize::MAX))
}

#[cfg(test)]
#[path = "attachments_tests.rs"]
mod tests;
