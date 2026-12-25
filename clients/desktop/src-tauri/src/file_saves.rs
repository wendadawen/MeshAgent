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
    file: Option<File>,
    temp: Option<TempPath>,
    name: String,
    dir: PathBuf,
    closed: bool,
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
        let mut tasks = tokio::task::JoinSet::new();
        for handle in drained {
            tasks.spawn(cleanup_handle(handle));
        }
        while tasks.join_next().await.is_some() {}
    }

    /// 应用退出或重启前同步清理全部未完成下载（有界等待），防止残留 `.part` 临时文件。
    pub fn abort_all_blocking(&self) {
        tauri::async_runtime::block_on(async {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.abort_all()).await;
        });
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
            drop_parts_blocking(Some(file), Some(temp)).await;
            return Err(ErrorPayload::new(ErrorCode::InvalidInput, reason));
        }
        let token = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        pending.insert(
            token,
            Arc::new(Mutex::new(PendingSave {
                file: Some(File::from_std(file)),
                temp: Some(temp),
                name: sanitize_download_name(&file_name),
                dir,
                closed: false,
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
            // 先关闭 OS 文件句柄再重命名发布，防止 Windows 共享锁阻止持久化。
            drop(std_file);
            publish_file(temp, &dir, &name)
        })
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
        let res = match decode_chunk(base64) {
            Ok(bytes) => {
                let mut save = handle.lock().await;
                if save.closed {
                    return Err(missing_save());
                }
                match save.file.as_mut() {
                    Some(file) => file.write_all(&bytes).await.map_err(storage_error),
                    None => return Err(missing_save()),
                }
            }
            Err(err) => Err(err),
        };
        if let Err(err) = res {
            drop(handle);
            self.abort_save(token).await;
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

/// 在阻塞线程池中严格按「先关闭 OS 文件句柄、再删除临时 `.part`」的顺序释放资源。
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

fn non_empty_or_download(text: &str) -> String {
    let trimmed = text.trim_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_download_name(raw: &str) -> String {
    const MAX_NAME_BYTES: usize = 240;
    let cleaned: String = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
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
    if let Some(dot) = safe.rfind('.').filter(|&d| d > 0 && d < safe.len() - 1) {
        let ext = &safe[dot..][..floor_char_boundary(&safe[dot..], 32)];
        let stem = safe[..dot][..floor_char_boundary(&safe[..dot], MAX_NAME_BYTES - ext.len())]
            .trim_end_matches(['.', ' ']);
        return non_empty_or_download(&format!("{stem}{ext}"));
    }
    non_empty_or_download(&safe[..floor_char_boundary(&safe, MAX_NAME_BYTES)])
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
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

    async fn begin(saves: &FileSaves, dir: &Path, name: &str) -> Result<u64, String> {
        saves
            .begin_save_in_dir(dir.to_owned(), name.to_owned())
            .await
            .map_err(|e| e.to_string())
    }

    fn count_part_files(dir: &Path) -> Result<usize, String> {
        let mut count = 0;
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            if name
                .to_str()
                .is_some_and(|n| n.starts_with(".meshagent-download-") && n.ends_with(".part"))
            {
                count += 1;
            }
        }
        Ok(count)
    }

    #[test]
    fn sanitizes_download_name_and_publishes_without_overwriting() -> Result<(), String> {
        for (raw, expected) in [
            ("../../etc/passwd", "passwd"),
            ("..hidden.txt", "hidden.txt"),
            ("report.pdf...  ", "report.pdf"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("COM1.tar.gz", "_COM1.tar.gz"),
            ("lpt9.", "_lpt9"),
            ("aux .log", "_aux .log"),
            ("file.CON", "file.CON"),
            ("a:b*c?d.md", "abcd.md"),
            ("   ", "download"),
        ] {
            assert_eq!(sanitize_download_name(raw), expected);
        }
        let truncated = sanitize_download_name(&format!("{}   ...txt", "a".repeat(235)));
        assert!(truncated.len() <= 240 && truncated.ends_with(".txt"));
        assert!(!truncated.ends_with(" .txt") && !truncated.ends_with("..txt"));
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

    fn assert_err<T>(res: SaveResult<T>, code: ErrorCode) {
        assert!(matches!(res, Err(err) if err.code == code));
    }

    #[tokio::test]
    async fn abort_all_releases_all_slots_and_removes_part_files() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let mut tokens = Vec::new();
        for idx in 0..MAX_SAVES {
            tokens.push(begin(&saves, dir.path(), &format!("archive-{idx}.bin")).await?);
        }
        assert_err(
            saves
                .begin_save_in_dir(dir.path().to_owned(), "overflow.bin".into())
                .await,
            ErrorCode::InvalidInput,
        );
        assert_eq!(count_part_files(dir.path())?, MAX_SAVES);

        let first = tokens[0];
        let chunk = base64::engine::general_purpose::STANDARD.encode(b"partial");
        saves
            .write_chunk(first, chunk)
            .await
            .map_err(|e| e.to_string())?;
        saves.abort_all().await;
        assert_eq!(count_part_files(dir.path())?, 0);
        assert_err(
            saves.write_chunk(first, String::new()).await,
            ErrorCode::NotFound,
        );

        let fresh = begin(&saves, dir.path(), "fresh.bin").await?;
        assert_eq!(count_part_files(dir.path())?, 1);
        saves.abort_save(fresh).await;
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }

    async fn active_handle(
        saves: &FileSaves,
        token: u64,
    ) -> Result<Arc<Mutex<PendingSave>>, String> {
        let map = saves.inner.pending.lock().await;
        map.get(&token)
            .cloned()
            .ok_or_else(|| "缺失待处理句柄".into())
    }

    #[tokio::test]
    async fn finish_and_abort_handle_active_ref_and_closed_flag() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let token = begin(&saves, dir.path(), "keep.bin").await?;
        let active_ref = active_handle(&saves, token).await?;
        assert_err(saves.finish_save(token).await, ErrorCode::Storage);
        assert!(saves.inner.pending.lock().await.contains_key(&token));
        drop(active_ref);
        assert_eq!(
            saves.finish_save(token).await.map_err(|e| e.to_string())?,
            "keep.bin"
        );
        assert!(dir.path().join("keep.bin").is_file());

        // 即便仍有克隆句柄未释放，abort_save 也必须立刻置 closed 并关闭文件句柄、删掉 .part。
        let aborted = begin(&saves, dir.path(), "aborted.bin").await?;
        let leaked_ref = active_handle(&saves, aborted).await?;
        saves.abort_save(aborted).await;
        assert_eq!(count_part_files(dir.path())?, 0);
        assert!(leaked_ref.lock().await.closed);
        drop(leaked_ref);
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_a_slow_save_does_not_block_other_tokens() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let a = begin(&saves, dir.path(), "a").await?;
        let b = begin(&saves, dir.path(), "b").await?;
        let handle = active_handle(&saves, a).await?;
        let writing = handle.lock().await;
        let cancelling = saves.abort_save(a);
        tokio::pin!(cancelling);
        tokio::select! {
            biased;
            () = &mut cancelling => return Err("取消未等待在途写入".into()),
            () = std::future::ready(()) => {}
        }
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            saves.write_chunk(b, "Yg==".into()),
        )
        .await;
        res.map_err(|_| "取消 A 阻塞了 B")?
            .map_err(|e| e.to_string())?;
        drop(writing);
        drop(handle);
        cancelling.await;
        saves.abort_save(b).await;
        assert_eq!(count_part_files(dir.path())?, 0);

        // 验证 abort_all 并发清理：单个句柄被慢写入占锁时，其余句柄仍能独立完成清理。
        let slow = begin(&saves, dir.path(), "slow").await?;
        let fast = begin(&saves, dir.path(), "fast").await?;
        let slow_handle = active_handle(&saves, slow).await?;
        let slow_writing = slow_handle.lock().await;
        let aborting = saves.abort_all();
        tokio::pin!(aborting);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while count_part_files(dir.path()).unwrap_or(2) > 1 {
                tokio::select! {
                    biased;
                    () = &mut aborting => break,
                    () = tokio::task::yield_now() => {}
                }
            }
        })
        .await
        .map_err(|_| "慢句柄阻塞了并发清理其他句柄")?;
        assert_eq!(count_part_files(dir.path())?, 1);
        drop(slow_writing);
        drop(slow_handle);
        tokio::time::timeout(std::time::Duration::from_secs(2), aborting)
            .await
            .map_err(|_| "释放慢句柄后 abort_all 超时")?;
        assert_eq!(count_part_files(dir.path())?, 0);
        assert_err(saves.finish_save(fast).await, ErrorCode::NotFound);
        Ok(())
    }

    #[tokio::test]
    async fn begin_queued_before_reload_and_write_chunk_errors_clean_part_files()
    -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let saves = FileSaves::default();
        let guard = saves.inner.pending.lock().await;
        let queued = saves.begin_save_in_dir(dir.path().to_owned(), "old".into());
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => return Err("创建下载未等待令牌锁".into()),
            () = std::future::ready(()) => {}
        }
        drop(guard);
        let ((), result) = tokio::join!(biased; saves.abort_all(), queued);
        assert_err(result, ErrorCode::InvalidInput);
        assert_eq!(count_part_files(dir.path())?, 0);

        let bad_b64 = begin(&saves, dir.path(), "bad.bin").await?;
        assert_err(
            saves.write_chunk(bad_b64, "!!!not-base64!!!".into()).await,
            ErrorCode::Storage,
        );
        assert_eq!(count_part_files(dir.path())?, 0);
        assert_err(saves.finish_save(bad_b64).await, ErrorCode::NotFound);

        let oversize = begin(&saves, dir.path(), "big.bin").await?;
        let big = "A".repeat(MAX_CHUNK_CHARS + 1);
        assert_err(
            saves.write_chunk(oversize, big).await,
            ErrorCode::InvalidInput,
        );
        assert_eq!(count_part_files(dir.path())?, 0);
        Ok(())
    }
}
