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
pub(crate) struct FileSaves {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Arc<Mutex<PendingSave>>>>,
}

fn storage_error(err: impl std::fmt::Display) -> ErrorPayload {
    ErrorPayload::new(ErrorCode::Storage, format!("保存下载文件失败：{err}"))
}

fn missing_save() -> ErrorPayload {
    ErrorPayload::new(ErrorCode::NotFound, "下载任务不存在或已结束")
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
    let trimmed = cleaned.trim_start_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        return "download".to_owned();
    }
    if trimmed.len() <= MAX_NAME_BYTES {
        return trimmed.to_owned();
    }
    if let Some(dot) = trimmed.rfind('.')
        && dot > 0
        && dot < trimmed.len() - 1
    {
        let ext = &trimmed[dot..];
        let ext = &ext[..ext.floor_char_boundary(32)];
        let stem = &trimmed[..dot];
        let stem = &stem[..stem.floor_char_boundary(MAX_NAME_BYTES - ext.len())];
        return format!("{stem}{ext}");
    }
    trimmed[..trimmed.floor_char_boundary(MAX_NAME_BYTES)].to_owned()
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
    if saves.pending.lock().await.len() >= MAX_SAVES {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "同时进行的下载任务过多",
        ));
    }
    let dir = app
        .path()
        .download_dir()
        .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
        .map_err(storage_error)?;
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
    let mut pending = saves.pending.lock().await;
    if pending.len() >= MAX_SAVES {
        drop(file);
        let _ = tokio::task::spawn_blocking(move || drop(temp)).await;
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "同时进行的下载任务过多",
        ));
    }
    let token = saves.next_id.fetch_add(1, Ordering::Relaxed);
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

#[tauri::command]
pub(crate) async fn mesh_write_save_file_chunk(
    saves: State<'_, FileSaves>,
    token: u64,
    base64: String,
) -> SaveResult<()> {
    if base64.len() > MAX_CHUNK_CHARS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "下载分片超过大小上限",
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .map_err(storage_error)?;
    let handle = saves
        .pending
        .lock()
        .await
        .get(&token)
        .cloned()
        .ok_or_else(missing_save)?;
    let mut save = handle.lock().await;
    save.file.write_all(&bytes).await.map_err(storage_error)
}

#[tauri::command]
pub(crate) async fn mesh_finish_save_file(
    saves: State<'_, FileSaves>,
    token: u64,
) -> SaveResult<String> {
    let handle = saves
        .pending
        .lock()
        .await
        .remove(&token)
        .ok_or_else(missing_save)?;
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

#[tauri::command]
pub(crate) async fn mesh_abort_save_file(
    saves: State<'_, FileSaves>,
    token: u64,
) -> SaveResult<()> {
    if let Some(handle) = saves.pending.lock().await.remove(&token) {
        let _ = handle.lock().await.file.shutdown().await;
        if let Ok(save) = Arc::try_unwrap(handle) {
            let _ = tokio::task::spawn_blocking(move || drop(save.into_inner())).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_download_name_and_publishes_without_overwriting() -> Result<(), String> {
        assert_eq!(sanitize_download_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_name("..hidden.txt"), "hidden.txt");
        assert_eq!(sanitize_download_name("a:b*c?d.md"), "abcd.md");
        assert_eq!(sanitize_download_name("   "), "download");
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
}
