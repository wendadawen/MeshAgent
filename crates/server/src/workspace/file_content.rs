//! 工作区文件预览与原始分片读取，共用规范化文件的安全打开逻辑。

use std::fs::Metadata;
use std::io::SeekFrom;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_protocol::{FileChunk, FileContent};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::traits::WorkspaceError;

const MAX_CODE_READ_BYTES: usize = 1024 * 1024;
const MAX_RICH_DOC_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_BINARY_PREVIEW_BYTES: u64 = 20 * 1024 * 1024;
/// 原始分片编码后不超过 512 KiB，适用于移动端原生桥。
const DOWNLOAD_CHUNK_BYTES: u64 = 384 * 1024;

fn preview_mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn text_read_limit_for_path(path: &Path) -> usize {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".canvas.data.json"))
    {
        return MAX_RICH_DOC_READ_BYTES;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm" | "svg" | "md" | "markdown" | "mdx") => MAX_RICH_DOC_READ_BYTES,
        _ => MAX_CODE_READ_BYTES,
    }
}

fn trim_incomplete_utf8_tail(buf: &[u8]) -> &[u8] {
    let len = buf.len();
    let tail_start = len.saturating_sub(3);
    for i in (tail_start..len).rev() {
        if (buf[i] & 0b1100_0000) != 0b1000_0000 {
            if let Err(err) = std::str::from_utf8(&buf[i..])
                && err.error_len().is_none()
            {
                return &buf[..i];
            }
            break;
        }
    }
    buf
}

fn decode_text_preview(mut buf: Vec<u8>, read_limit: usize, size: u64) -> (String, bool, bool) {
    let truncated = buf.len() > read_limit || size > read_limit as u64;
    if buf.len() > read_limit {
        buf.truncate(read_limit);
    }
    if is_probably_binary(&buf) {
        return (String::new(), false, true);
    }
    let slice = if truncated {
        let trimmed = trim_incomplete_utf8_tail(&buf);
        // 若截断落在 CRLF 中间，回退末尾孤立 `\r` 避免正文尾部残缺换行。
        trimmed.strip_suffix(b"\r").unwrap_or(trimmed)
    } else {
        &buf
    };
    (
        String::from_utf8_lossy(slice).into_owned(),
        truncated,
        false,
    )
}

pub(super) fn is_probably_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

fn file_revision(meta: &Metadata) -> String {
    let revision = format!(
        "{}:{:?}:{:?}",
        meta.len(),
        meta.modified().ok(),
        meta.created().ok()
    );
    #[cfg(unix)]
    let revision = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{revision}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        )
    };
    revision
}

fn io_error(err: std::io::Error) -> WorkspaceError {
    match err.kind() {
        std::io::ErrorKind::NotFound => WorkspaceError::NotFound(err.to_string()),
        _ => WorkspaceError::Io(err.to_string()),
    }
}

fn open_regular_file_sync(path: &Path) -> Result<(std::fs::File, Metadata), WorkspaceError> {
    let before = std::fs::symlink_metadata(path).map_err(io_error)?;
    if before.file_type().is_symlink()
        || !before.is_file()
        || std::fs::canonicalize(path).map_err(io_error)? != path
    {
        return Err(WorkspaceError::InvalidPath(
            "目标不是已授权的普通文件".into(),
        ));
    }
    crate::fs_util::verify_single_hardlink(&before, path)
        .map_err(|err| WorkspaceError::FileAccessDenied(err.to_string()))?;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    super::external_files::apply_no_follow_nonblock(&mut options);
    let file = options.open(path).map_err(io_error)?;
    let after = file.metadata().map_err(io_error)?;
    if !after.is_file() {
        return Err(WorkspaceError::InvalidPath(
            "目标不是已授权的普通文件".into(),
        ));
    }
    crate::fs_util::verify_single_hardlink(&after, path)
        .map_err(|err| WorkspaceError::FileAccessDenied(err.to_string()))?;
    if file_revision(&before) != file_revision(&after) {
        return Err(WorkspaceError::Io("打开期间文件已变化，请重试".into()));
    }
    // 打开后复核路径仍指向同一单链接普通文件且未被替换，封闭中间目录替换竞态窗口。
    let after_lstat = std::fs::symlink_metadata(path).map_err(io_error)?;
    if after_lstat.file_type().is_symlink()
        || !after_lstat.is_file()
        || !crate::fs_util::same_file_identity(&after_lstat, &after)
        || std::fs::canonicalize(path).map_err(io_error)? != path
    {
        return Err(WorkspaceError::Io("打开期间文件已变化，请重试".into()));
    }
    Ok((file, after))
}

async fn open_regular_file(path: &Path) -> Result<(File, Metadata), WorkspaceError> {
    let target = path.to_path_buf();
    let (std_file, meta) = tokio::task::spawn_blocking(move || open_regular_file_sync(&target))
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))??;
    Ok((File::from_std(std_file), meta))
}

pub(super) async fn read_file_chunk(
    path: &Path,
    offset: u64,
    expected_revision: Option<&str>,
) -> Result<FileChunk, WorkspaceError> {
    let (mut file, meta) = open_regular_file(path).await?;
    let size = meta.len();
    let revision = file_revision(&meta);
    let changed = || WorkspaceError::Io("下载期间源文件已变化，请重新下载".into());
    if expected_revision.is_some_and(|expected| expected != revision) {
        return Err(changed());
    }
    if offset > size || (offset != 0 && expected_revision.is_none()) {
        return Err(WorkspaceError::InvalidPath(
            "下载分片偏移或文件版本无效".into(),
        ));
    }
    let mut bytes = vec![0; (size - offset).min(DOWNLOAD_CHUNK_BYTES) as usize];
    file.seek(SeekFrom::Start(offset)).await.map_err(io_error)?;
    file.read_exact(&mut bytes).await.map_err(io_error)?;
    if file_revision(&file.metadata().await.map_err(io_error)?) != revision {
        return Err(changed());
    }
    Ok(FileChunk {
        file_name: path
            .file_name()
            .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned()),
        mime_type: preview_mime_for_path(path)
            .unwrap_or("application/octet-stream")
            .to_owned(),
        size,
        revision,
        offset,
        data_base64: BASE64.encode(bytes),
    })
}

pub(super) async fn read_file_content(
    target: &Path,
    display_path_str: String,
) -> Result<FileContent, WorkspaceError> {
    let (mut file, meta) = open_regular_file(target).await?;
    let size = meta.len();
    let revision = file_revision(&meta);
    let changed = || WorkspaceError::Io("预览期间文件已变化，请刷新".into());
    let preview_mime = preview_mime_for_path(target);
    if let Some(mime) = preview_mime
        && mime != "image/svg+xml"
    {
        if size <= MAX_BINARY_PREVIEW_BYTES {
            let mut raw = Vec::with_capacity(size as usize);
            (&mut file)
                .take(MAX_BINARY_PREVIEW_BYTES + 1)
                .read_to_end(&mut raw)
                .await
                .map_err(io_error)?;
            if raw.len() as u64 > MAX_BINARY_PREVIEW_BYTES
                || raw.len() as u64 != size
                || file_revision(&file.metadata().await.map_err(io_error)?) != revision
            {
                return Err(changed());
            }
            return Ok(FileContent {
                path: display_path_str,
                content: String::new(),
                truncated: false,
                binary: true,
                size,
                mime_type: Some(mime.to_owned()),
                data_base64: Some(BASE64.encode(&raw)),
                git_status: None,
                git_staged: false,
                git_path: None,
            });
        }
        return Ok(FileContent {
            path: display_path_str,
            content: String::new(),
            truncated: true,
            binary: true,
            size,
            mime_type: Some(mime.to_owned()),
            data_base64: None,
            git_status: None,
            git_staged: false,
            git_path: None,
        });
    }

    let read_limit = text_read_limit_for_path(target);
    let mut buf = Vec::with_capacity((size as usize).min(read_limit + 1));
    (&mut file)
        .take((read_limit + 1) as u64)
        .read_to_end(&mut buf)
        .await
        .map_err(|err| WorkspaceError::Io(err.to_string()))?;
    // 复核文件版本与实际读取长度，防止并发截断/改写返回自相矛盾的 size/truncated/content。
    let expected_len = size.min((read_limit + 1) as u64);
    if buf.len() as u64 != expected_len
        || file_revision(&file.metadata().await.map_err(io_error)?) != revision
    {
        return Err(changed());
    }

    let (content, truncated, binary) = decode_text_preview(buf, read_limit, size);
    if binary {
        return Ok(FileContent {
            path: display_path_str,
            content: String::new(),
            truncated: false,
            binary: true,
            size,
            mime_type: None,
            data_base64: None,
            git_status: None,
            git_staged: false,
            git_path: None,
        });
    }
    Ok(FileContent {
        path: display_path_str,
        content,
        truncated,
        binary: false,
        size,
        mime_type: preview_mime.map(str::to_owned),
        data_base64: None,
        git_status: None,
        git_staged: false,
        git_path: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_multibyte_utf8_never_emits_trailing_replacement_char() {
        let text = "前缀ASCII与中文测试🚀结尾";
        let bytes = text.as_bytes();
        // 逐字节枚举所有截断切点，确认任何多字节字符中间截断均回退到完整 UTF-8 边界且不含 U+FFFD。
        for limit in 1..bytes.len() {
            let (decoded, truncated, binary) =
                decode_text_preview(bytes.to_vec(), limit, bytes.len() as u64);
            assert!(truncated && !binary);
            assert!(
                !decoded.contains(char::REPLACEMENT_CHARACTER),
                "limit={limit} 产生了尾部替代字符: {decoded:?}"
            );
            assert!(text.starts_with(&decoded));
        }
    }

    #[test]
    fn binary_detection_scans_past_8k_and_crlf_truncation_trims_lone_cr() {
        let mut buf = vec![b'a'; 9000];
        buf[8500] = 0;
        assert!(is_probably_binary(&buf));
        let (_, _, binary) = decode_text_preview(buf, MAX_CODE_READ_BYTES, 9000);
        assert!(binary);

        let crlf = b"abc\r\ndef".to_vec();
        let (decoded, truncated, binary) = decode_text_preview(crlf, 4, 8);
        assert!(truncated && !binary);
        assert_eq!(decoded, "abc");
    }
}
