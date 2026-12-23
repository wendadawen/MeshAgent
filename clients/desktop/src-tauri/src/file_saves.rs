//! 将原始文件分片写入系统下载目录，成功后原子发布文件名。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use mesh_protocol::{ErrorCode, ErrorPayload};
use tauri::{AppHandle, Manager, State};
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const MAX_CHUNK_CHARS: usize = 512 * 1024;
const MAX_SAVES: usize = 8;
type SaveResult<T> = Result<T, ErrorPayload>;

struct PendingSave {
    file: File,
    temp: TempPath,
    name: String,
    dir: PathBuf,
}

#[derive(Default)]
struct FileSavesInner {
    next_id: AtomicU64,
    generation: AtomicU64,
    pending: Mutex<HashMap<u64, Arc<Mutex<PendingSave>>>>,
}

#[derive(Clone, Default)]
pub(crate) struct FileSaves {
    inner: Arc<FileSavesInner>,
}

impl FileSaves {
    /// 关闭并清理全部未完成下载（删除临时 `.part` 文件并释放并发槽位），用于 WebView 重载或窗口销毁。
    pub async fn abort_all(&self) {
        self.inner.generation.fetch_add(1, Ordering::AcqRel);
        let drained: Vec<Arc<Mutex<PendingSave>>> = {
            let mut pending = self.inner.pending.lock().await;
            pending.drain().map(|(_, handle)| handle).collect()
        };
        for handle in drained {
            cleanup_handle(handle).await;
        }
    }

    async fn begin_save_in_dir(&self, dir: PathBuf, file_name: String) -> SaveResult<u64> {
        // 首次等待前绑定页面世代，避免排队中的旧请求跨越重载。
        let epoch = self.inner.generation.load(Ordering::Acquire);
        if self.inner.pending.lock().await.len() >= MAX_SAVES {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "同时进行的下载任务过多",
            ));
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(storage_error)?;
        let path = dir.clone();
        let temp = tokio::task::spawn_blocking(move || {
            tempfile::Builder::new()
                .prefix(".meshagent-download-")
                .suffix(".part")
                .tempfile_in(path)
        })
        .await
        .map_err(storage_error)?
        .map_err(storage_error)?;
        let (file, temp) = temp.into_parts();
        let mut pending = self.inner.pending.lock().await;
        let rejection = if self.inner.generation.load(Ordering::Acquire) != epoch {
            Some("页面已重载，下载任务已取消")
        } else if pending.len() >= MAX_SAVES {
            Some("同时进行的下载任务过多")
        } else {
            None
        };
        if let Some(reason) = rejection {
            drop(pending);
            let _ = tokio::task::spawn_blocking(move || drop((file, temp))).await;
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, reason));
        }
        let token = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        pending.insert(
            token,
            Arc::new(Mutex::new(PendingSave {
                file: File::from_std(file),
                temp,
                name: sanitize_download_name(&file_name),
                dir,
            })),
        );
        Ok(token)
    }

    async fn abort_save(&self, token: u64) {
        let handle = self.inner.pending.lock().await.remove(&token);
        if let Some(handle) = handle {
            cleanup_handle(handle).await;
        }
    }

    async fn finish_save(&self, token: u64) -> SaveResult<String> {
        let handle = {
            let mut pending = self.inner.pending.lock().await;
            let Some(entry) = pending.get(&token) else {
                return Err(missing_save());
            };
            // 先在锁内确认无在途分片持有克隆引用，再移除令牌，避免误删仍在写入的下载任务。
            if Arc::strong_count(entry) != 1 {
                return Err(storage_error("仍有未完成的下载分片正在写入"));
            }
            pending.remove(&token).ok_or_else(missing_save)?
        };
        let PendingSave {
            mut file,
            temp,
            name,
            dir,
        } = Arc::into_inner(handle)
            .ok_or_else(|| storage_error("仍有未完成的下载分片正在写入"))?
            .into_inner();
        file.flush().await.map_err(storage_error)?;
        file.sync_all().await.map_err(storage_error)?;
        drop(file);
        tokio::task::spawn_blocking(move || publish_file(temp, &dir, &name))
            .await
            .map_err(storage_error)?
    }

    async fn write_chunk(&self, token: u64, base64: String) -> SaveResult<()> {
        let handle = self
            .inner
            .pending
            .lock()
            .await
            .get(&token)
            .cloned()
            .ok_or_else(missing_save)?;
        if base64.len() > MAX_CHUNK_CHARS {
            drop(handle);
            self.abort_save(token).await;
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "下载分片超过大小上限",
            ));
        }
        let bytes = match base64::engine::general_purpose::STANDARD.decode(base64) {
            Ok(bytes) => bytes,
            Err(err) => {
                drop(handle);
                self.abort_save(token).await;
                return Err(storage_error(err));
            }
        };
        let write_res = {
            let mut save = handle.lock().await;
            save.file.write_all(&bytes).await.map_err(storage_error)
        };
        if let Err(err) = write_res {
            drop(handle);
            self.abort_save(token).await;
            return Err(err);
        }
        Ok(())
    }
}

async fn cleanup_handle(handle: Arc<Mutex<PendingSave>>) {
    {
        let mut save = handle.lock().await;
        let _ = save.file.shutdown().await;
    }
    if let Ok(save) = Arc::try_unwrap(handle) {
        let _ = tokio::task::spawn_blocking(move || drop(save.into_inner())).await;
    }
}

fn storage_error(err: impl std::fmt::Display) -> ErrorPayload {
    ErrorPayload::new(ErrorCode::Storage, format!("保存下载文件失败：{err}"))
}

fn missing_save() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::NotFound, "下载任务不存在或已结束")
}

fn is_windows_reserved_device(stem: &str) -> bool {
    let upper = stem.trim_end_matches(' ').to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (bytes.starts_with(b"COM") || bytes.starts_with(b"LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

fn sanitize_download_name(raw: &str) -> String {
    const MAX_NAME_BYTES: usize = 240;
    let base = raw
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    let cleaned: String = base
        .chars()
        .filter(|ch| {
            !ch.is_control() && !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        return "download".to_owned();
    }
    let first_part = trimmed.split('.').next().unwrap_or("");
    let safe = if is_windows_reserved_device(first_part) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    if safe.len() <= MAX_NAME_BYTES {
        return safe;
    }
    if let Some(dot) = safe.rfind('.')
        && dot > 0
        && dot < safe.len() - 1
    {
        let ext = &safe[dot..];
        let ext = &ext[..floor_char_boundary(ext, 32)];
        let stem = &safe[..dot];
        let stem = stem[..floor_char_boundary(stem, MAX_NAME_BYTES - ext.len())]
            .trim_end_matches(['.', ' ']);
        let combined = format!("{stem}{ext}");
        let trimmed = combined.trim_matches(['.', ' ']);
        return if trimmed.is_empty() {
            "download".to_owned()
        } else {
            trimmed.to_owned()
        };
    }
    let truncated = safe[..floor_char_boundary(&safe, MAX_NAME_BYTES)]
        .trim_end_matches(['.', ' '])
        .to_owned();
    if truncated.is_empty() {
        "download".to_owned()
    } else {
        truncated
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn publish_file(mut temp: TempPath, dir: &Path, name: &str) -> SaveResult<String> {
    let (stem, ext) = name
        .rsplit_once('.')
        .map_or((name, ""), |(stem, ext)| (stem, ext));
    for idx in 0..=999 {
        let candidate = match (idx, ext) {
            (0, _) => name.to_owned(),
            (_, "") => format!("{stem} ({idx})"),
            _ => format!("{stem} ({idx}).{ext}"),
        };
        match temp.persist_noclobber(dir.join(&candidate)) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => temp = err.path,
            Err(err) => return Err(storage_error(err.error)),
        }
    }
    Err(storage_error("同名文件过多"))
}

#[tauri::command]
pub(crate) async fn mesh_begin_save_file(
    app: AppHandle,
    saves: State<'_, FileSaves>,
    file_name: String,
) -> SaveResult<u64> {
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
        .map_err(storage_error)?;
    saves.begin_save_in_dir(dir, file_name).await
}

#[tauri::command]
pub(crate) async fn mesh_write_save_file_chunk(
    saves: State<'_, FileSaves>,
    token: u64,
    base64: String,
) -> SaveResult<()> {
    saves.write_chunk(token, base64).await
}

#[tauri::command]
pub(crate) async fn mesh_finish_save_file(
    saves: State<'_, FileSaves>,
    token: u64,
) -> SaveResult<String> {
    saves.finish_save(token).await
}

#[tauri::command]
pub(crate) async fn mesh_abort_save_file(
    saves: State<'_, FileSaves>,
    token: u64,
) -> SaveResult<()> {
    saves.abort_save(token).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_download_name_and_publishes_without_overwriting() -> Result<(), String> {
        assert_eq!(sanitize_download_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_name("..hidden.txt"), "hidden.txt");
        assert_eq!(sanitize_download_name("report.pdf...  "), "report.pdf");
        assert_eq!(sanitize_download_name("CON"), "_CON");
        assert_eq!(sanitize_download_name("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_download_name("COM1.tar.gz"), "_COM1.tar.gz");
        assert_eq!(sanitize_download_name("lpt9."), "_lpt9");
        assert_eq!(sanitize_download_name("aux .log"), "_aux .log");
        assert_eq!(sanitize_download_name("file.CON"), "file.CON");
        assert_eq!(sanitize_download_name("a:b*c?d.md"), "abcd.md");
        assert_eq!(sanitize_download_name("   "), "download");
        let long_trailing = format!("{}   ...txt", "a".repeat(235));
        let truncated = sanitize_download_name(&long_trailing);
        assert!(truncated.len() <= 240);
        assert!(
            truncated.ends_with(".txt")
                && !truncated.ends_with(" .txt")
                && !truncated.ends_with("..txt")
        );
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        std::fs::write(dir.path().join("report.pdf"), b"original").map_err(|e| e.to_string())?;
        let file = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
        std::fs::write(file.path(), b"new").map_err(|e| e.to_string())?;
        let saved = publish_file(file.into_temp_path(), dir.path(), "report.pdf")
            .map_err(|e| e.to_string())?;
        assert_eq!(saved, "report (1).pdf");
        assert_eq!(
            std::fs::read(dir.path().join("report.pdf")).ok().as_deref(),
            Some(b"original".as_slice())
        );
        assert_eq!(
            std::fs::read(dir.path().join(saved)).ok().as_deref(),
            Some(b"new".as_slice())
        );
        Ok(())
    }

    fn count_part_files(dir: &Path) -> Result<usize, String> {
        let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
        let mut count = 0;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_name().to_str().is_some_and(|name| {
                name.starts_with(".meshagent-download-") && name.ends_with(".part")
            }) {
                count += 1;
            }
        }
        Ok(count)
    }

    #[tokio::test]
    async fn abort_all_releases_all_slots_and_removes_part_files() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let mut tokens = Vec::new();
        for idx in 0..MAX_SAVES {
            let token = saves
                .begin_save_in_dir(dir.path().to_path_buf(), format!("archive-{idx}.bin"))
                .await
                .map_err(|e| e.to_string())?;
            tokens.push(token);
        }
        // 占满全部槽位后，新的下载应立即被并发上限拒绝。
        let overflow = saves
            .begin_save_in_dir(dir.path().to_path_buf(), "overflow.bin".to_owned())
            .await;
        assert!(matches!(
            overflow,
            Err(err) if err.code == ErrorCode::InvalidInput
        ));
        assert_eq!(count_part_files(dir.path())?, MAX_SAVES);

        // 写入部分分片后调用 abort_all，应回收全部句柄、删除临时 .part 文件并释放槽位。
        if let Some(&first) = tokens.first() {
            saves
                .write_chunk(
                    first,
                    base64::engine::general_purpose::STANDARD.encode(b"partial"),
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        saves.abort_all().await;
        assert_eq!(count_part_files(dir.path())?, 0);

        // 旧令牌失效，新下载可重新申请槽位。
        if let Some(&first) = tokens.first() {
            let stale = saves.write_chunk(first, String::new()).await;
            assert!(matches!(stale, Err(err) if err.code == ErrorCode::NotFound));
        }
        let fresh = saves
            .begin_save_in_dir(dir.path().to_path_buf(), "fresh.bin".to_owned())
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(count_part_files(dir.path())?, 1);
        saves.abort_save(fresh).await;
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn finish_save_keeps_token_when_chunk_reference_is_active() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let token = saves
            .begin_save_in_dir(dir.path().to_path_buf(), "keep.bin".to_owned())
            .await
            .map_err(|e| e.to_string())?;
        let active_ref = saves
            .inner
            .pending
            .lock()
            .await
            .get(&token)
            .cloned()
            .ok_or("应存在待完成句柄")?;
        let busy = saves.finish_save(token).await;
        assert!(matches!(busy, Err(err) if err.code == ErrorCode::Storage));
        assert!(saves.inner.pending.lock().await.contains_key(&token));
        drop(active_ref);
        let saved = saves.finish_save(token).await.map_err(|e| e.to_string())?;
        assert_eq!(saved, "keep.bin");
        assert!(dir.path().join("keep.bin").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_a_slow_save_does_not_block_other_tokens() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let begin = |name: &str| saves.begin_save_in_dir(dir.path().to_owned(), name.to_owned());
        let a = begin("a").await.map_err(|e| e.to_string())?;
        let b = begin("b").await.map_err(|e| e.to_string())?;
        let handle = saves
            .inner
            .pending
            .lock()
            .await
            .get(&a)
            .cloned()
            .ok_or("缺失下载")?;
        let writing = handle.lock().await;
        let cancelling = saves.abort_save(a);
        tokio::pin!(cancelling);
        // 先轮询取消操作，确保已摘下 A 且在等待 A 的文件锁。
        tokio::select! {
            biased;
            () = &mut cancelling => return Err("取消未等待在途写入".into()),
            () = std::future::ready(()) => {}
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            saves.write_chunk(b, "Yg==".into()),
        )
        .await
        .map_err(|_| "取消 A 阻塞了 B")?
        .map_err(|e| e.to_string())?;
        drop(writing);
        drop(handle);
        cancelling.await;
        saves.abort_save(b).await;
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn begin_queued_before_reload_cannot_join_new_generation() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let guard = saves.inner.pending.lock().await;
        let begin = saves.begin_save_in_dir(dir.path().to_owned(), "old".into());
        tokio::pin!(begin);
        tokio::select! {
            biased;
            _ = &mut begin => return Err("创建下载未等待令牌锁".into()),
            () = std::future::ready(()) => {}
        }
        drop(guard);
        let ((), result) = tokio::join!(biased; saves.abort_all(), begin);
        assert!(matches!(result, Err(e) if e.code == ErrorCode::InvalidInput));
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn write_chunk_error_aborts_pending_save_and_cleans_part_file() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let bad_b64 = saves
            .begin_save_in_dir(dir.path().to_owned(), "bad.bin".into())
            .await
            .map_err(|e| e.to_string())?;
        assert!(matches!(
            saves.write_chunk(bad_b64, "!!!not-base64!!!".into()).await,
            Err(e) if e.code == ErrorCode::Storage
        ));
        assert_eq!(count_part_files(dir.path())?, 0);
        assert!(matches!(
            saves.finish_save(bad_b64).await,
            Err(e) if e.code == ErrorCode::NotFound
        ));

        let oversize = saves
            .begin_save_in_dir(dir.path().to_owned(), "big.bin".into())
            .await
            .map_err(|e| e.to_string())?;
        assert!(matches!(
            saves
                .write_chunk(oversize, "A".repeat(MAX_CHUNK_CHARS + 1))
                .await,
            Err(e) if e.code == ErrorCode::InvalidInput
        ));
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }
}
