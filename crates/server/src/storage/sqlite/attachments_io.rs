//! 会话图片附件外置存储的底层文件校验、引用解析与磁盘扫描辅助。

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::fs_util::{open_regular_readonly, verify_single_hardlink};
use crate::storage::StoreError;
use crate::storage::sqlite::fs_err;

pub(super) const BLOB_REF_PREFIX: &str = "mesh-blob:sha256:";

pub(super) fn is_hex_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn strip_blob_ref(raw: &str) -> Option<&str> {
    raw.trim_start().strip_prefix(BLOB_REF_PREFIX)
}

pub(super) fn is_blob_ref(data_base64: &str) -> bool {
    strip_blob_ref(data_base64).is_some()
}

pub(super) fn blob_path(attachments_dir: &Path, hex_digest: &str) -> Option<PathBuf> {
    is_hex_digest(hex_digest).then(|| {
        attachments_dir
            .join(&hex_digest[..2])
            .join(format!("{hex_digest}.bin"))
    })
}

pub(super) fn strip_ascii_ws(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        std::borrow::Cow::Owned(raw.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

pub(super) fn verify_real_dir_or_missing(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("附件目录为软链或非目录: {}", dir.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// 校验附件文件路径为真实单链接普通文件（拒绝软链与多硬链接 `nlink > 1`），与只读水合保持对称。
pub(super) fn verify_blob_file(dir: &Path, path: &Path) -> io::Result<Option<u64>> {
    if !verify_real_dir_or_missing(dir)? {
        return Ok(None);
    }
    if let Some(b) = path.parent()
        && !verify_real_dir_or_missing(b)?
    {
        return Ok(None);
    }
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
            verify_single_hardlink(&m, path)?;
            Ok(Some(m.len()))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("附件路径为软链或非普通文件: {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 读取并校验外置附件的真实字节与 SHA-256 摘要，阻断损坏/截断文件透传。
pub(super) fn read_verified_blob(
    attachments_dir: &Path,
    path: &Path,
    expected_digest: &str,
) -> io::Result<Vec<u8>> {
    verify_blob_file(attachments_dir, path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "外置图片附件缺失"))?;
    let mut data = Vec::new();
    open_regular_readonly(path)?.read_to_end(&mut data)?;
    if crate::util::sha256_hex(&data) != expected_digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "外置图片附件 SHA-256 校验失败",
        ));
    }
    Ok(data)
}

pub(super) fn collect_image_digests_from_value(
    images: &serde_json::Value,
    out: &mut HashSet<String>,
) {
    let Some(items) = images.as_array() else {
        return;
    };
    for item in items {
        if let Some(raw) = item.get("data_base64").and_then(serde_json::Value::as_str)
            && let Some(d) = strip_blob_ref(raw)
            && is_hex_digest(d)
        {
            out.insert(d.to_owned());
        }
    }
}

/// 从 `events.payload_json` 提取被引用的附件摘要：
/// - 合法 JSON 对象仅检查 `images[*].data_base64` 与 `queue[*].images[*].data_base64`，
///   不受非图片字段损坏影响（防止误删活图），也不因正文提及前缀钉死孤儿；
/// - 若整条 JSON 语法损坏无法解析，保守扫描其中的 `mesh-blob:sha256:<64hex>` 摘要以避免 GC 误删。
pub(super) fn extract_referenced_digests(payload: &str, out: &mut HashSet<String>) {
    match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::Object(map)) => {
            if let Some(images) = map.get("images") {
                collect_image_digests_from_value(images, out);
            }
            if let Some(queue) = map.get("queue").and_then(serde_json::Value::as_array) {
                for item in queue {
                    if let Some(images) = item.get("images") {
                        collect_image_digests_from_value(images, out);
                    }
                }
            }
        }
        Ok(_) => {}
        Err(_) => {
            let mut rest = payload;
            while let Some(pos) = rest.find(BLOB_REF_PREFIX) {
                let Some(after) = rest.get(pos + BLOB_REF_PREFIX.len()..) else {
                    break;
                };
                if let Some(cand) = after.get(..64)
                    && is_hex_digest(cand)
                {
                    out.insert(cand.to_owned());
                }
                rest = after;
            }
        }
    }
}

pub(super) type DiskBlobs = (Vec<(String, PathBuf)>, Vec<PathBuf>, Vec<PathBuf>);

pub(super) fn list_disk_blobs(root: &Path) -> Result<DiskBlobs, StoreError> {
    if !verify_real_dir_or_missing(root).map_err(fs_err)? {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let buckets = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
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
                crate::fs_util::verify_single_link_regular_or_missing(&fp),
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
