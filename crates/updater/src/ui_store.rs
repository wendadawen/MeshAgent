//! 跨端共享前端热更包的本地激活状态、防白屏自动回滚、陈旧清理与安全静态资源读取。

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::util::{STALE_TMP_MAX_AGE, compare_semver, is_metadata_stale, parse_semver};

/// 跨端共享前端热更包持久化根目录（位于应用私有 `app_data_dir` 内）。
pub const UI_BUNDLES_DIR: &str = "ui-bundles";
/// 指向当前生效热更包的原子元数据文件。
pub(crate) const ACTIVE_UI_FILE: &str = "active.json";
/// 未确认启动成功前最多尝试加载次数；达到阈值后自动清除并回落内置前端，防止坏包锁死应用。
pub const MAX_UNCONFIRMED_UI_BOOTS: u8 = 2;

const MAX_ACTIVE_RECORD_BYTES: u64 = 16 * 1024;
const MAX_SERVED_ASSET_BYTES: u64 = 32 * 1024 * 1024;

/// 持久化在 `ui-bundles/active.json` 的当前激活前端热更记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveUiRecord {
    pub version: String,
    pub min_native_version: String,
    pub protocol_version: u16,
    pub bundle_dir: String,
    pub confirmed: bool,
    pub boot_attempts: u8,
}

/// 经启动校验确认可用的本地前端热更包句柄。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUiBundle {
    pub version: String,
    pub dir: PathBuf,
    pub confirmed: bool,
}

/// 校验热更子目录名（仅允许 `v<semver-safe>` 单段目录名，拦截路径分隔符、遍历与隐藏前缀）。
pub(crate) fn is_safe_bundle_dir_name(name: &str) -> bool {
    name.starts_with('v')
        && name.len() >= 2
        && name.len() <= 140
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub(crate) fn ui_bundles_root(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(UI_BUNDLES_DIR)
}

pub(crate) fn active_record_path(app_data_dir: &Path) -> PathBuf {
    ui_bundles_root(app_data_dir).join(ACTIVE_UI_FILE)
}

fn read_regular_sync(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() > 1 {
            return None;
        }
    }
    let file = File::open(path).ok()?;
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.len() > max_bytes {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fd_meta.nlink() > 1 || fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
            return None;
        }
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= max_bytes).then_some(buf)
}

pub(crate) fn write_json_atomic_sync<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建{label}目录失败: {err}"))?;
    }
    let body =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化{label}失败: {err}"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(ACTIVE_UI_FILE);
    let pid = std::process::id();
    let mut created = None;
    for _ in 0..64 {
        let seq = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let tmp = path.with_file_name(format!(".{name}.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("创建临时{label}失败: {err}")),
        }
    }
    let Some((tmp, mut file)) = created else {
        return Err(format!("创建临时{label}失败: 临时文件名连续冲突"));
    };
    let write_res = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入临时{label}失败: {err}"));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("原子落盘{label}失败: {err}"));
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn validate_record_for_host(
    app_data_dir: &Path,
    record: &ActiveUiRecord,
    native_version: &str,
    protocol_version: u16,
) -> Option<PathBuf> {
    if record.protocol_version != protocol_version {
        return None;
    }
    if !is_safe_bundle_dir_name(&record.bundle_dir) {
        return None;
    }
    let native_ver = parse_semver(native_version).ok()?;
    let min_ver = parse_semver(&record.min_native_version).ok()?;
    let ui_ver = parse_semver(&record.version).ok()?;
    // 宿主版本低于热更包最低要求，或宿主已升级到不低于该热更包版本时，一律使用内置前端。
    if native_ver.cmp_precedence(&min_ver).is_lt() || ui_ver.cmp_precedence(&native_ver).is_le() {
        return None;
    }
    let dir = ui_bundles_root(app_data_dir).join(&record.bundle_dir);
    let dir_meta = fs::symlink_metadata(&dir).ok()?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return None;
    }
    let index = dir.join("index.html");
    let index_meta = fs::symlink_metadata(&index).ok()?;
    if !index_meta.is_file() || index_meta.len() == 0 {
        return None;
    }
    Some(dir)
}

fn read_active_record(app_data_dir: &Path) -> Option<ActiveUiRecord> {
    let bytes = read_regular_sync(&active_record_path(app_data_dir), MAX_ACTIVE_RECORD_BYTES)?;
    serde_json::from_slice(&bytes).ok()
}

/// 解析当前宿主可加载的本地已激活前端热更包。
///
/// 当 `record_boot == true` 且热更包尚未确认稳定时递增启动计数；达到 `MAX_UNCONFIRMED_UI_BOOTS` 后自动清除并回落内置前端。
pub fn load_active_ui_bundle(
    app_data_dir: &Path,
    native_version: &str,
    protocol_version: u16,
    record_boot: bool,
) -> Option<ResolvedUiBundle> {
    let mut record = read_active_record(app_data_dir)?;
    let dir = validate_record_for_host(app_data_dir, &record, native_version, protocol_version)?;
    if !record.confirmed {
        if record.boot_attempts >= MAX_UNCONFIRMED_UI_BOOTS {
            tracing::warn!(
                version = %record.version,
                attempts = record.boot_attempts,
                "未确认前端热更包连续启动失败，自动回滚至内置前端"
            );
            clear_active_ui_bundle(app_data_dir);
            return None;
        }
        if record_boot {
            record.boot_attempts = record.boot_attempts.saturating_add(1);
            if let Err(err) = write_json_atomic_sync(
                &active_record_path(app_data_dir),
                &record,
                "前端热更启动计数",
            ) {
                tracing::warn!("写入前端热更启动计数失败: {err}");
            }
        }
    }
    Some(ResolvedUiBundle {
        version: record.version,
        dir,
        confirmed: record.confirmed,
    })
}

/// 前端首屏成功连通宿主并完成初始化后调用，标记当前热更包健康稳定（结束回滚观察期）。
pub fn confirm_active_ui_bundle(
    app_data_dir: &Path,
    native_version: &str,
    protocol_version: u16,
) -> bool {
    let Some(mut record) = read_active_record(app_data_dir) else {
        return false;
    };
    if validate_record_for_host(app_data_dir, &record, native_version, protocol_version).is_none() {
        return false;
    }
    if record.confirmed && record.boot_attempts == 0 {
        return true;
    }
    record.confirmed = true;
    record.boot_attempts = 0;
    write_json_atomic_sync(
        &active_record_path(app_data_dir),
        &record,
        "前端热更确认状态",
    )
    .is_ok()
}

/// 主动撤销当前激活前端热更指针（回滚至宿主内置前端）。
pub fn clear_active_ui_bundle(app_data_dir: &Path) {
    let _ = fs::remove_file(active_record_path(app_data_dir));
}

/// 清理已过时的旧版前端热更目录与超期暂存目录（启动期与安装成功后调用）。
pub fn cleanup_stale_ui_bundles(app_data_dir: &Path, native_version: &str, protocol_version: u16) {
    let root = ui_bundles_root(app_data_dir);
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let active_dir_name = read_active_record(app_data_dir).and_then(|rec| {
        if validate_record_for_host(app_data_dir, &rec, native_version, protocol_version).is_some()
        {
            Some(rec.bundle_dir)
        } else {
            // 宿主已升级到 >= 热更包版本、宿主低于热更包最低要求，或协议已变，顺手清理过时 active.json。
            if compare_semver(&rec.version, native_version).is_some_and(|o| o.is_le())
                || compare_semver(&rec.min_native_version, native_version)
                    .is_some_and(|o| o.is_gt())
                || rec.protocol_version != protocol_version
            {
                clear_active_ui_bundle(app_data_dir);
            }
            None
        }
    });
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ACTIVE_UI_FILE {
            continue;
        }
        if active_dir_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        let path = entry.path();
        if name.starts_with(".staging-")
            || name.starts_with(".old-")
            || name.starts_with(".active.json.")
        {
            let stale = fs::symlink_metadata(&path)
                .ok()
                .is_some_and(|m| is_metadata_stale(&m, now, STALE_TMP_MAX_AGE));
            if !stale {
                continue;
            }
        }
        if fs::symlink_metadata(&path)
            .ok()
            .is_some_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
        {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 从已规范化的前端热更根目录安全读取单个静态资源（防目录逃逸与软链），返回 `(bytes, mime, is_html)`。
///
/// 调用方可缓存 `fs::canonicalize(bundle_dir)` 结果，避免每次请求重复解析根目录软链。
pub fn serve_ui_bundle_file_in_canon_root(
    canon_root: &Path,
    request_path: &str,
) -> Option<(Vec<u8>, &'static str, bool)> {
    let raw_path = request_path.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode_utf8(raw_path)?;
    if decoded.contains('\0') || decoded.contains('\\') || decoded.chars().any(char::is_control) {
        return None;
    }
    let trimmed = decoded.trim_start_matches('/');
    let rel_str = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    let mut rel = PathBuf::new();
    for comp in Path::new(rel_str).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => rel.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let mut candidate = canon_root.join(&rel);
    let exists_file = fs::symlink_metadata(&candidate)
        .ok()
        .is_some_and(|m| m.is_file() && !m.file_type().is_symlink());
    if !exists_file {
        // 对 SPA 路由回落 index.html；带扩展名的缺失静态资源不伪装成 HTML。
        if rel.extension().is_some() {
            return None;
        }
        candidate = canon_root.join("index.html");
    }
    let canon_target = fs::canonicalize(&candidate).ok()?;
    if !canon_target.starts_with(canon_root) {
        return None;
    }
    let bytes = read_regular_sync(&canon_target, MAX_SERVED_ASSET_BYTES)?;
    let ext = canon_target
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mime = mime_for_ext(&ext);
    let is_html = ext == "html" || ext == "htm";
    Some((bytes, mime, is_html))
}

/// 从已激活前端热更目录安全读取单个静态资源（防目录逃逸与软链），返回 `(bytes, mime, is_html)`。
pub fn serve_ui_bundle_file(
    bundle_dir: &Path,
    request_path: &str,
) -> Option<(Vec<u8>, &'static str, bool)> {
    let canon_root = fs::canonicalize(bundle_dir).ok()?;
    serve_ui_bundle_file_in_canon_root(&canon_root, request_path)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
