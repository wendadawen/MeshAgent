//! 将原始文件分片写入系统下载目录，成功后原子发布文件名（纯 Rust，零 Tauri 依赖）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use mesh_protocol::{ErrorCode, ErrorPayload};
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use std::time::{Duration, Instant};

const MAX_CHUNK_CHARS: usize = 512 * 1024;
const MAX_SAVES: usize = 8;
const STALE_PART_MAX_AGE: Duration = Duration::from_secs(10 * 60);
const IDLE_SAVE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const BEGIN_IO_TIMEOUT: Duration = Duration::from_secs(10);
type SaveResult<T> = Result<T, ErrorPayload>;

struct PendingSave {
    file: Option<File>,
    temp: Option<TempPath>,
    name: String,
    dir: PathBuf,
    closed: bool,
    last_active: Instant,
}

struct SaveEntry {
    created_gen: u64,
    handle: Arc<Mutex<PendingSave>>,
}

#[derive(Default)]
struct FileSavesInner {
    next_id: AtomicU64,
    generation: AtomicU64,
    pending: Mutex<HashMap<u64, SaveEntry>>,
}

#[derive(Clone, Default)]
pub struct FileSaves {
    inner: Arc<FileSavesInner>,
}

impl FileSaves {
    /// 读取当前窗口保存代际（供 `prepare_rpc` 同步捕获新保存任务所属页面代际）。
    pub fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// 同步推进窗口保存代际并返回新代际号（供旧页面 `mesh_window_reset` 划界）。
    pub fn bump_generation(&self) -> u64 {
        self.inner
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// 启动期异步清理下载目录中遗留的过期 `.meshagent-download-*.part` 残片（严格拒绝软链）。
    pub fn spawn_cleanup_stale_parts(&self, dir: PathBuf) {
        tokio::task::spawn_blocking(move || {
            let _ = cleanup_stale_parts_in_dir(&dir, STALE_PART_MAX_AGE);
        });
    }

    /// 关闭并清理全部未完成下载（删除临时 `.part` 文件并释放并发槽位；用于进程退出）。
    pub async fn abort_all(&self) {
        self.bump_generation();
        let drained: Vec<Arc<Mutex<PendingSave>>> = {
            let mut pending = self.inner.pending.lock().await;
            pending.drain().map(|(_, entry)| entry.handle).collect()
        };
        cleanup_handles(drained).await;
    }

    /// 仅清理 `created_gen < reset_gen` 的旧页面未完成下载，不再二次推进代际或误杀新页面保存。
    pub async fn abort_before_generation(&self, reset_gen: u64) {
        let drained = {
            let mut pending = self.inner.pending.lock().await;
            drain_stale_entries(&mut pending, reset_gen)
        };
        cleanup_handles(drained).await;
    }

    /// 回收闲置超期的僵尸保存任务及其 `.part` 临时文件，防止慢盘或泄漏请求永久占满 `MAX_SAVES` 槽位。
    /// 在持句柄锁且确认超期时同步置 `closed = true` 并摘除 `(file, temp)`，杜绝释锁后 `write_chunk` 续写竞态。
    async fn reclaim_idle_saves(&self, max_idle: Duration) -> usize {
        let now = Instant::now();
        let expired_parts: Vec<(Option<File>, Option<TempPath>)> = {
            let mut pending = self.inner.pending.lock().await;
            let mut stale_tokens = Vec::new();
            let mut parts = Vec::new();
            for (&token, entry) in pending.iter() {
                let Ok(mut save) = entry.handle.try_lock() else {
                    continue;
                };
                if !save.closed && now.saturating_duration_since(save.last_active) >= max_idle {
                    save.closed = true;
                    parts.push((save.file.take(), save.temp.take()));
                    stale_tokens.push(token);
                }
            }
            for token in stale_tokens {
                pending.remove(&token);
            }
            parts
        };
        let count = expired_parts.len();
        for (file, temp) in expired_parts {
            let std_file = match file {
                Some(mut file) => {
                    let _ = file.shutdown().await;
                    Some(file.into_std().await)
                }
                None => None,
            };
            drop_parts_blocking(std_file, temp).await;
        }
        count
    }

    pub async fn begin_save_in_dir(&self, dir: PathBuf, file_name: String) -> SaveResult<u64> {
        let epoch = self.current_generation();
        self.begin_save_in_dir_with_epoch(dir, file_name, epoch)
            .await
    }

    pub async fn begin_save_in_dir_with_epoch(
        &self,
        dir: PathBuf,
        file_name: String,
        epoch: u64,
    ) -> SaveResult<u64> {
        if self.current_generation() != epoch {
            return Err(reloaded_error());
        }
        self.abort_before_generation(epoch).await;
        let _ = self.reclaim_idle_saves(IDLE_SAVE_TIMEOUT).await;
        if self.inner.pending.lock().await.len() >= MAX_SAVES {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "同时进行的下载任务过多",
            ));
        }
        tokio::time::timeout(BEGIN_IO_TIMEOUT, tokio::fs::create_dir_all(&dir))
            .await
            .map_err(|_| storage_error("创建下载目录超时"))?
            .map_err(storage_error)?;
        let path = dir.clone();
        let temp = tokio::time::timeout(
            BEGIN_IO_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                tempfile::Builder::new()
                    .prefix(".meshagent-download-")
                    .suffix(".part")
                    .tempfile_in(path)
            }),
        )
        .await
        .map_err(|_| storage_error("创建临时下载文件超时"))?
        .map_err(storage_error)?
        .map_err(storage_error)?;
        let (file, temp) = temp.into_parts();
        let mut pending = self.inner.pending.lock().await;
        let stale_handles = if self.current_generation() == epoch {
            drain_stale_entries(&mut pending, epoch)
        } else {
            Vec::new()
        };
        let rejection = if self.current_generation() != epoch {
            Some("页面已重载，下载任务已取消")
        } else if pending.len() >= MAX_SAVES {
            Some("同时进行的下载任务过多")
        } else {
            None
        };
        if let Some(reason) = rejection {
            drop(pending);
            cleanup_handles(stale_handles).await;
            drop_parts_blocking(Some(file), Some(temp)).await;
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, reason));
        }
        let token = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        pending.insert(
            token,
            SaveEntry {
                created_gen: epoch,
                handle: Arc::new(Mutex::new(PendingSave {
                    file: Some(File::from_std(file)),
                    temp: Some(temp),
                    name: sanitize_download_name(&file_name),
                    dir,
                    closed: false,
                    last_active: Instant::now(),
                })),
            },
        );
        drop(pending);
        cleanup_handles(stale_handles).await;
        Ok(token)
    }

    pub async fn abort_save(&self, token: u64) {
        let entry = self.inner.pending.lock().await.remove(&token);
        if let Some(entry) = entry {
            cleanup_handle(entry.handle).await;
        }
    }

    pub async fn finish_save(&self, token: u64) -> SaveResult<String> {
        let handle = {
            let mut pending = self.inner.pending.lock().await;
            let current_gen = self.current_generation();
            let Some(entry) = pending.get(&token) else {
                return Err(missing_save());
            };
            if entry.created_gen < current_gen {
                let stale = pending.remove(&token).map(|e| e.handle);
                drop(pending);
                if let Some(handle) = stale {
                    cleanup_handle(handle).await;
                }
                return Err(reloaded_error());
            }
            if Arc::strong_count(&entry.handle) != 1 {
                return Err(storage_error("仍有未完成的下载分片正在写入"));
            }
            pending.remove(&token).ok_or_else(missing_save)?.handle
        };
        let (mut file, temp, name, dir) = {
            let mut save = handle.lock().await;
            if save.closed {
                return Err(missing_save());
            }
            save.closed = true;
            let (Some(file), Some(temp)) = (save.file.take(), save.temp.take()) else {
                return Err(missing_save());
            };
            (file, temp, save.name.clone(), save.dir.clone())
        };
        let flush_res = async {
            file.flush().await?;
            file.sync_all().await
        }
        .await;
        let std_file = file.into_std().await;
        if let Err(err) = flush_res {
            drop_parts_blocking(Some(std_file), Some(temp)).await;
            return Err(storage_error(err));
        }
        tokio::task::spawn_blocking(move || {
            drop(std_file);
            publish_file(temp, &dir, &name)
        })
        .await
        .map_err(storage_error)?
    }

    pub async fn write_chunk(&self, token: u64, base64: String) -> SaveResult<()> {
        let handle = {
            let mut pending = self.inner.pending.lock().await;
            let current_gen = self.current_generation();
            let Some(entry) = pending.get(&token) else {
                return Err(missing_save());
            };
            if entry.created_gen < current_gen {
                let stale = pending.remove(&token).map(|e| e.handle);
                drop(pending);
                if let Some(handle) = stale {
                    cleanup_handle(handle).await;
                }
                return Err(reloaded_error());
            }
            Arc::clone(&entry.handle)
        };
        let failure = match decode_chunk(base64) {
            Ok(bytes) => {
                let mut save = handle.lock().await;
                if save.closed {
                    return Err(missing_save());
                }
                save.last_active = Instant::now();
                let write_res = match save.file.as_mut() {
                    Some(file) => file.write_all(&bytes).await.map_err(storage_error),
                    None => return Err(missing_save()),
                };
                match write_res {
                    Ok(()) => None,
                    Err(err) => {
                        save.closed = true;
                        Some((err, save.file.take(), save.temp.take()))
                    }
                }
            }
            Err(err) => {
                let mut save = handle.lock().await;
                if save.closed {
                    return Err(err);
                }
                save.closed = true;
                Some((err, save.file.take(), save.temp.take()))
            }
        };
        if let Some((err, file, temp)) = failure {
            {
                let mut pending = self.inner.pending.lock().await;
                if pending
                    .get(&token)
                    .is_some_and(|e| Arc::ptr_eq(&e.handle, &handle))
                {
                    pending.remove(&token);
                }
            }
            drop(handle);
            let std_file = match file {
                Some(mut file) => {
                    let _ = file.shutdown().await;
                    Some(file.into_std().await)
                }
                None => None,
            };
            drop_parts_blocking(std_file, temp).await;
            return Err(err);
        }
        Ok(())
    }
}

fn decode_chunk(base64: String) -> SaveResult<Vec<u8>> {
    if base64.len() > MAX_CHUNK_CHARS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "下载分片超过大小上限",
        ));
    }
    base64::engine::general_purpose::STANDARD
        .decode(base64)
        .map_err(storage_error)
}

async fn drop_parts_blocking(file: Option<std::fs::File>, temp: Option<TempPath>) {
    let _ = tokio::task::spawn_blocking(move || {
        drop(file);
        drop(temp);
    })
    .await;
}

async fn cleanup_handle(handle: Arc<Mutex<PendingSave>>) {
    let (file, temp) = {
        let mut save = handle.lock().await;
        if save.closed {
            return;
        }
        save.closed = true;
        (save.file.take(), save.temp.take())
    };
    let std_file = match file {
        Some(mut file) => {
            let _ = file.shutdown().await;
            Some(file.into_std().await)
        }
        None => None,
    };
    drop_parts_blocking(std_file, temp).await;
}

fn cleanup_stale_parts_in_dir(dir: &Path, max_age: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".meshagent-download-") || !name_str.ends_with(".part") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn storage_error(err: impl std::fmt::Display) -> ErrorPayload {
    ErrorPayload::new(ErrorCode::Storage, format!("保存下载文件失败：{err}"))
}

fn reloaded_error() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::InvalidInput, "页面已重载，下载任务已取消")
}

fn drain_stale_entries(
    pending: &mut HashMap<u64, SaveEntry>,
    cutoff_gen: u64,
) -> Vec<Arc<Mutex<PendingSave>>> {
    let stale: Vec<u64> = pending
        .iter()
        .filter(|(_, entry)| entry.created_gen < cutoff_gen)
        .map(|(&token, _)| token)
        .collect();
    stale
        .into_iter()
        .filter_map(|token| pending.remove(&token).map(|entry| entry.handle))
        .collect()
}

async fn cleanup_handles(drained: Vec<Arc<Mutex<PendingSave>>>) {
    let mut tasks = tokio::task::JoinSet::new();
    for handle in drained {
        tasks.spawn(cleanup_handle(handle));
    }
    while tasks.join_next().await.is_some() {}
}

fn missing_save() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::NotFound, "下载任务不存在或已结束")
}

fn is_windows_reserved_device(stem: &str) -> bool {
    let upper = stem
        .trim_end_matches(|ch: char| ch.is_whitespace())
        .to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    if (prefix == "COM" || prefix == "LPT")
        && let (Some(digit), None) = (chars.next(), chars.next())
    {
        return matches!(digit, '0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}');
    }
    false
}

fn trim_edge_dots_and_space(text: &str) -> &str {
    let trimmed = text.trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
    let lead = trimmed.trim_start_matches(char::is_whitespace);
    if let Some(rest) = lead.strip_prefix('.')
        && !rest.is_empty()
        && !rest.starts_with('.')
        && !rest.starts_with(char::is_whitespace)
    {
        return lead;
    }
    lead.trim_matches(|ch: char| ch == '.' || ch.is_whitespace())
}

fn guard_windows_reserved(name: &str) -> String {
    let first_part = name.split('.').next().unwrap_or("");
    if is_windows_reserved_device(first_part) {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

fn non_empty_or_download(text: &str) -> String {
    let trimmed = trim_edge_dots_and_space(text);
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_download_name(raw: &str) -> String {
    const MAX_NAME_BYTES: usize = 240;
    let cleaned: String = raw
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !crate::commands::is_bidi_or_invisible_format(*ch)
                && !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = trim_edge_dots_and_space(&cleaned);
    if trimmed.is_empty() {
        return "download".to_owned();
    }
    let safe = guard_windows_reserved(trimmed);
    let truncated = if safe.len() <= MAX_NAME_BYTES {
        safe
    } else if let Some(dot) = safe.rfind('.').filter(|&d| d > 0 && d < safe.len() - 1) {
        let ext = &safe[dot..][..floor_char_boundary(&safe[dot..], 32)];
        let stem = safe[..dot][..floor_char_boundary(&safe[..dot], MAX_NAME_BYTES - ext.len())]
            .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
        non_empty_or_download(&format!("{stem}{ext}"))
    } else {
        non_empty_or_download(&safe[..floor_char_boundary(&safe, MAX_NAME_BYTES)])
    };
    guard_windows_reserved(&truncated)
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn split_download_stem_ext(name: &str) -> (&str, &str) {
    const COMPOUND_EXTS: &[&str] = &[
        ".tar.gz",
        ".tar.bz2",
        ".tar.xz",
        ".tar.zst",
        ".tar.lz",
        ".tar.lzma",
        ".tar.sz",
        ".tar.z",
    ];
    for ext in COMPOUND_EXTS {
        if name.len() > ext.len() {
            let split = name.len() - ext.len();
            if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(ext) {
                return (&name[..split], &name[split..]);
            }
        }
    }
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => (&name[..stem.len()], &name[stem.len()..]),
        _ => (name, ""),
    }
}

fn publish_file(mut temp: TempPath, dir: &Path, name: &str) -> SaveResult<String> {
    const MAX_DUPLICATE_INDEX: u64 = 100_000;
    let (stem, ext) = split_download_stem_ext(name);
    for idx in 0..=MAX_DUPLICATE_INDEX {
        let candidate = match (idx, ext) {
            (0, _) => name.to_owned(),
            (_, "") => format!("{stem} ({idx})"),
            _ => format!("{stem} ({idx}){ext}"),
        };
        match temp.persist_noclobber(dir.join(&candidate)) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => temp = err.path,
            Err(err) => return Err(storage_error(err.error)),
        }
    }
    Err(storage_error("同名文件过多"))
}

#[cfg(test)]
#[path = "file_saves_tests.rs"]
mod tests;
