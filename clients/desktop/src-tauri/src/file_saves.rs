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
        let failure = match decode_chunk(base64) {
            Ok(bytes) => {
                let mut save = handle.lock().await;
                if save.closed {
                    return Err(missing_save());
                }
                let write_res = match save.file.as_mut() {
                    Some(file) => file.write_all(&bytes).await.map_err(storage_error),
                    None => return Err(missing_save()),
                };
                match write_res {
                    Ok(()) => None,
                    Err(err) => {
                        // 在释放句柄锁前立刻标记关闭并摘除文件/临时路径，阻止并发 finish_save 发布残缺文件。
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
                if pending.get(&token).is_some_and(|e| Arc::ptr_eq(e, &handle)) {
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
    // 保留单个前导点的合法点文件（如 .env、.gitignore），仍剥除多前导点与纯点/空白。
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
    // 截断与裁剪尾随空白/点号后可能再次暴露 Windows 保留设备名，必须二次复检。
    guard_windows_reserved(&truncated)
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// 拆分下载文件主干与保留扩展名（保护 `.env` 等点文件与 `.tar.*` 双扩展名归档）。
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
#[path = "file_saves_tests.rs"]
mod tests;
