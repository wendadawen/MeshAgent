//! 零 `unsafe`、零额外外部归档依赖的严格 `.tar.gz` 解包器（供跨端共享前端热更包使用）。
//!
//! 仅允许普通文件与目录，拒绝软链/硬链/特殊设备、路径穿越、Windows 保留设备名、越界大小与 zip/tar 炸弹，并校验入口 `index.html`。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::ui_bundle::VerifiedUiRelease;
use crate::ui_store::{
    ActiveUiRecord, ResolvedUiBundle, active_record_path, cleanup_stale_ui_bundles,
    is_safe_bundle_dir_name, ui_bundles_root, write_json_atomic_sync,
};
use crate::util::{parse_semver, strip_v_prefix};

static STAGE_NONCE: AtomicU64 = AtomicU64::new(1);

const TAR_BLOCK: usize = 512;
const MAX_UI_FILES: usize = 2_000;
const MAX_UI_ENTRIES: usize = MAX_UI_FILES * 4;
const MAX_UI_UNPACKED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UI_SINGLE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_EXT_META_BYTES: u64 = 64 * 1024;

fn padded_tar_bytes(size: u64) -> Result<u64, String> {
    let block = TAR_BLOCK as u64;
    let rem = size % block;
    if rem == 0 {
        Ok(size)
    } else {
        size.checked_add(block - rem)
            .ok_or_else(|| "前端更新包条目对齐大小溢出".to_owned())
    }
}

fn account_decompressed(total_decompressed: &mut u64, delta: u64) -> Result<(), String> {
    *total_decompressed = total_decompressed
        .checked_add(delta)
        .ok_or_else(|| "前端更新包解压总大小超出安全上限".to_owned())?;
    if *total_decompressed > MAX_UI_UNPACKED_BYTES {
        return Err("前端更新包解压总大小超出安全上限".into());
    }
    Ok(())
}

/// 测试辅助入口：按路径打开归档并调用流式安全解包器。
#[cfg(test)]
pub(crate) fn extract_ui_tar_gz(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    let file = File::open(archive_path).map_err(|err| format!("打开前端更新包失败: {err}"))?;
    extract_ui_tar_gz_from_file(file, dest_dir)
}

/// 从已完成校验并 `seek(0)` 的 `.tar.gz` 文件句柄中安全解包前端静态资源到空目录 `dest_dir`。
pub(crate) fn extract_ui_tar_gz_from_file(file: File, dest_dir: &Path) -> Result<(), String> {
    let mut decoder = GzDecoder::new(file);
    let mut header = [0u8; TAR_BLOCK];
    let mut zero_blocks = 0u8;
    let mut total_entries = 0usize;
    let mut total_files = 0usize;
    let mut total_decompressed_bytes = 0u64;
    let mut pax_path: Option<String> = None;
    let mut gnu_long_name: Option<String> = None;

    loop {
        if !read_exact_or_eof(&mut decoder, &mut header)? {
            break;
        }
        account_decompressed(&mut total_decompressed_bytes, TAR_BLOCK as u64)?;
        if header.iter().all(|&b| b == 0) {
            zero_blocks = zero_blocks.saturating_add(1);
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;
        verify_header_checksum(&header)?;
        let size = parse_tar_size(&header[124..136])?;
        let typeflag = header[156];

        total_entries = total_entries.saturating_add(1);
        if total_entries > MAX_UI_ENTRIES {
            return Err("前端更新包条目总数超出安全上限".into());
        }

        match typeflag {
            b'x' => {
                if size > MAX_EXT_META_BYTES {
                    return Err("前端更新包PAX 扩展头超出安全上限".into());
                }
                account_decompressed(&mut total_decompressed_bytes, padded_tar_bytes(size)?)?;
                let data = read_meta_payload(&mut decoder, size, "PAX 扩展头")?;
                if let Some(p) = parse_pax_path(&data)? {
                    pax_path = Some(p);
                }
                continue;
            }
            b'g' => {
                if size > MAX_EXT_META_BYTES {
                    return Err("前端更新包PAX 全局头超出安全上限".into());
                }
                account_decompressed(&mut total_decompressed_bytes, padded_tar_bytes(size)?)?;
                let _ = read_meta_payload(&mut decoder, size, "PAX 全局头")?;
                continue;
            }
            b'L' => {
                if size > MAX_EXT_META_BYTES {
                    return Err("前端更新包GNU 长路径头超出安全上限".into());
                }
                account_decompressed(&mut total_decompressed_bytes, padded_tar_bytes(size)?)?;
                let data = read_meta_payload(&mut decoder, size, "GNU 长路径头")?;
                let raw = String::from_utf8(data)
                    .map_err(|_| "前端更新包长路径不是有效 UTF-8".to_owned())?;
                gnu_long_name = Some(raw.trim_end_matches('\0').to_owned());
                continue;
            }
            b'0' | 0 => {
                // 无条件消费两侧扩展路径，避免同时出现 PAX 与 GNU 长路径时后者泄漏到下一条目。
                let (pax, gnu) = (pax_path.take(), gnu_long_name.take());
                let raw_name = pax.or(gnu).unwrap_or_else(|| header_name(&header));
                let rel = validate_relative_entry(&raw_name, false)?;
                total_files = total_files.saturating_add(1);
                if total_files > MAX_UI_FILES {
                    return Err("前端更新包文件数量超出安全上限".into());
                }
                if size > MAX_UI_SINGLE_FILE_BYTES {
                    return Err("前端更新包单个文件超出安全大小上限".into());
                }
                account_decompressed(&mut total_decompressed_bytes, padded_tar_bytes(size)?)?;
                let out_path = dest_dir.join(&rel);
                ensure_real_dirs(dest_dir, out_path.parent())?;
                write_regular_file(&mut decoder, &out_path, size)?;
                skip_tar_padding(&mut decoder, size)?;
            }
            b'5' => {
                let (pax, gnu) = (pax_path.take(), gnu_long_name.take());
                let raw_name = pax.or(gnu).unwrap_or_else(|| header_name(&header));
                if size != 0 {
                    return Err("前端更新包目录条目携带异常载荷".into());
                }
                if let Some(rel) = validate_dir_entry(&raw_name)? {
                    ensure_real_dirs(dest_dir, Some(&dest_dir.join(rel)))?;
                }
            }
            other => {
                return Err(format!(
                    "前端更新包包含不受支持的条目类型（0x{other:02x}），已拒绝解包"
                ));
            }
        }
    }

    let index_path = dest_dir.join("index.html");
    let meta = fs::symlink_metadata(&index_path)
        .map_err(|_| "前端更新包缺少入口文件 index.html".to_owned())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("前端更新包入口文件 index.html 无效或为空".into());
    }
    Ok(())
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err("前端更新包归档不完整（意外 EOF）".into()),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("读取前端更新包失败: {err}")),
        }
    }
    Ok(true)
}

fn verify_header_checksum(header: &[u8; TAR_BLOCK]) -> Result<(), String> {
    let expected = parse_octal(&header[148..156])?;
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &b) in header.iter().enumerate() {
        let byte = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    if expected == unsigned_sum || (signed_sum >= 0 && expected == signed_sum as u64) {
        Ok(())
    } else {
        Err("前端更新包 tar 头校验和无效".into())
    }
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    let text = std::str::from_utf8(field)
        .map_err(|_| "tar 头数值字段非 UTF-8".to_owned())?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| format!("tar 头八进制数值无效: {text}"))
}

pub(crate) fn parse_tar_size(field: &[u8]) -> Result<u64, String> {
    if let Some(&first) = field.first()
        && first & 0x80 != 0
    {
        // GNU base-256 最高位为 1，次高位为符号位：拒绝负数并严格检测每字节乘 256 溢出。
        if first & 0x40 != 0 {
            return Err("tar 条目大小不能为负数".into());
        }
        let mut val = u64::from(first & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or_else(|| "tar 条目大小溢出".to_owned())?;
        }
        return Ok(val);
    }
    parse_octal(field)
}

fn header_name(header: &[u8; TAR_BLOCK]) -> String {
    let name = cstr_lossy(&header[0..100]);
    let prefix = cstr_lossy(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn cstr_lossy(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn read_meta_payload(reader: &mut impl Read, size: u64, label: &str) -> Result<Vec<u8>, String> {
    if size > MAX_EXT_META_BYTES {
        return Err(format!("前端更新包{label}超出安全上限"));
    }
    let len = usize::try_from(size).map_err(|_| format!("{label}长度溢出"))?;
    let mut buf = vec![0u8; len];
    if len > 0 && !read_exact_or_eof(reader, &mut buf)? {
        return Err(format!("前端更新包{label}截断"));
    }
    skip_tar_padding(reader, size)?;
    Ok(buf)
}

/// 纯字节切片解析 PAX 扩展头中的 `path=` 记录，避免按字节长度切 `&str` 在多字节 UTF-8 字符中间 panic。
pub(crate) fn parse_pax_path(data: &[u8]) -> Result<Option<String>, String> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            return Err("前端更新包 PAX 扩展头缺少长度分隔符".into());
        };
        let len_str = std::str::from_utf8(&rest[..space])
            .map_err(|_| "前端更新包 PAX 长度字段非 UTF-8".to_owned())?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| "前端更新包 PAX 记录长度无效".to_owned())?;
        if rec_len <= space + 1 || rec_len > rest.len() {
            return Err("前端更新包 PAX 记录长度越界".into());
        }
        let record = &rest[space + 1..rec_len];
        rest = &rest[rec_len..];
        let trimmed = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(val) = trimmed.strip_prefix(b"path=") {
            let path = std::str::from_utf8(val)
                .map_err(|_| "前端更新包 PAX 路径不是有效 UTF-8".to_owned())?;
            return Ok(Some(path.to_owned()));
        }
    }
    Ok(None)
}

fn validate_dir_entry(raw: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    validate_relative_entry(trimmed, true).map(Some)
}

/// 拦截空段、冒号、尾随点/空格以及 Windows 保留设备名（裸名或首个 `.` 之前，大小写不敏感）。
fn is_forbidden_component(seg: &str) -> bool {
    if seg.is_empty() || seg.contains(':') || seg.ends_with('.') || seg.ends_with(' ') {
        return true;
    }
    let stem = seg.split('.').next().unwrap_or(seg);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub(crate) fn validate_relative_entry(raw: &str, allow_dir: bool) -> Result<PathBuf, String> {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err("前端更新包条目路径包含非法字符".into());
    }
    if raw.starts_with('/') {
        return Err("前端更新包禁止包含绝对路径".into());
    }
    let mut clean = PathBuf::new();
    let mut depth = 0usize;
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| "前端更新包路径段非 UTF-8".to_owned())?;
                if is_forbidden_component(s) {
                    return Err("前端更新包路径段包含非法名称或后缀".into());
                }
                depth += 1;
                if depth > 24 {
                    return Err("前端更新包目录层级过深".into());
                }
                clean.push(s);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("前端更新包包含越界路径穿越片段".into());
            }
        }
    }
    if clean.as_os_str().is_empty() && !allow_dir {
        return Err("前端更新包包含空文件路径".into());
    }
    Ok(clean)
}

fn ensure_real_dirs(root: &Path, target: Option<&Path>) -> Result<(), String> {
    let Some(target) = target else {
        return Ok(());
    };
    let rel = target
        .strip_prefix(root)
        .map_err(|_| "前端更新包目标目录逃逸根目录".to_owned())?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err("前端更新包目标目录包含非法路径段".into());
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Err("前端更新包路径存在非目录或软链冲突".into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| format!("创建前端更新子目录失败: {e}"))?;
            }
            Err(err) => return Err(format!("检查前端更新子目录失败: {err}")),
        }
    }
    Ok(())
}

fn write_regular_file(reader: &mut impl Read, out_path: &Path, size: u64) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err("前端更新包目标路径存在软链或目录冲突".into());
        }
        fs::remove_file(out_path).map_err(|err| format!("清理重复前端资源失败: {err}"))?;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o644);
    }
    let mut out = opts
        .open(out_path)
        .map_err(|err| format!("创建前端更新文件失败: {err}"))?;
    let mut remaining = size;
    let mut buf = [0u8; 32 * 1024];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        match reader.read(&mut buf[..want]) {
            Ok(0) => return Err("前端更新包文件内容截断".into()),
            Ok(n) => {
                out.write_all(&buf[..n])
                    .map_err(|err| format!("写入前端更新文件失败: {err}"))?;
                remaining -= n as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("读取前端更新文件内容失败: {err}")),
        }
    }
    out.flush()
        .map_err(|err| format!("刷新前端更新文件失败: {err}"))?;
    Ok(())
}

fn skip_tar_padding(reader: &mut impl Read, size: u64) -> Result<(), String> {
    let rem = usize::try_from(size % (TAR_BLOCK as u64)).unwrap_or(0);
    if rem == 0 {
        return Ok(());
    }
    let pad = TAR_BLOCK - rem;
    let mut discard = [0u8; TAR_BLOCK];
    if !read_exact_or_eof(reader, &mut discard[..pad])? {
        return Err("前端更新包块对齐填充截断".into());
    }
    Ok(())
}

/// 单次打开归档并同步完成 `lstat`/`fstat` 一致性（防软链/硬链/TOCTOU）、定长与 SHA-256 校验，最后 `seek(0)` 复用于解包。
fn open_and_verify_archive_sync(
    archive_path: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<File, String> {
    let meta = fs::symlink_metadata(archive_path)
        .map_err(|err| format!("读取前端热更归档元数据失败: {err}"))?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() != expected_size {
        return Err("前端热更归档文件无效或大小不匹配".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 {
            return Err("前端热更归档存在硬链接，已拒绝解包".into());
        }
    }
    let mut file =
        File::open(archive_path).map_err(|err| format!("打开前端热更归档失败: {err}"))?;
    let fd_meta = file
        .metadata()
        .map_err(|err| format!("读取前端热更归档句柄元数据失败: {err}"))?;
    if !fd_meta.is_file() || fd_meta.len() != expected_size {
        return Err("前端热更归档句柄无效或大小不匹配".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fd_meta.nlink() != 1 || fd_meta.dev() != meta.dev() || fd_meta.ino() != meta.ino() {
            return Err("前端热更归档打开期间发生替换或存在硬链接，已拒绝解包".into());
        }
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| format!("校验前端热更归档失败: {err}"))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    if total != expected_size
        || !hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected_sha256)
    {
        return Err("前端热更归档 SHA-256 校验失败，已中止安装".into());
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("重置前端热更归档游标失败: {err}"))?;
    Ok(file)
}

/// 核验已下载的前端热更归档、安全解包到暂存目录、原子切换目标目录并写入 `active.json`（待首屏确认）。
pub fn install_ui_bundle_from_archive(
    app_data_dir: &Path,
    archive_path: &Path,
    release: &VerifiedUiRelease,
    native_version: &str,
) -> Result<ResolvedUiBundle, String> {
    let native_ver = parse_semver(native_version)?;
    let min_ver = parse_semver(&release.min_native_version)?;
    let ui_ver = parse_semver(&release.version)?;
    if native_ver.cmp_precedence(&min_ver).is_lt() {
        return Err("当前应用原生版本过低，请先更新完整客户端".into());
    }
    if ui_ver.cmp_precedence(&native_ver).is_le() {
        return Err("前端热更包版本未高于当前原生版本".into());
    }
    let verified_file = open_and_verify_archive_sync(archive_path, &release.sha256, release.size)?;

    let root = ui_bundles_root(app_data_dir);
    fs::create_dir_all(&root).map_err(|err| format!("创建前端热更目录失败: {err}"))?;
    let safe_ver = strip_v_prefix(&release.version).replace('+', ".");
    let bundle_dir_name = format!("v{safe_ver}");
    if !is_safe_bundle_dir_name(&bundle_dir_name) {
        return Err("前端热更包目标目录名非法".into());
    }
    let nonce = STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
    let staging_dir = root.join(format!(
        ".staging-{safe_ver}-{}-{nonce}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir(&staging_dir).map_err(|err| format!("创建前端热更暂存目录失败: {err}"))?;
    if let Err(err) = extract_ui_tar_gz_from_file(verified_file, &staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let final_dir = root.join(&bundle_dir_name);
    let old_backup = root.join(format!(".old-{safe_ver}-{}-{nonce}", std::process::id()));
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&old_backup);
        fs::rename(&final_dir, &old_backup)
            .map_err(|err| format!("备份同版本前端目录失败: {err}"))?;
    }
    if let Err(err) = fs::rename(&staging_dir, &final_dir) {
        if old_backup.exists() {
            let _ = fs::rename(&old_backup, &final_dir);
        }
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("原子发布前端热更目录失败: {err}"));
    }
    let _ = fs::remove_dir_all(&old_backup);

    let record = ActiveUiRecord {
        version: release.version.clone(),
        min_native_version: release.min_native_version.clone(),
        protocol_version: release.protocol_version,
        bundle_dir: bundle_dir_name,
        confirmed: false,
        boot_attempts: 0,
    };
    write_json_atomic_sync(&active_record_path(app_data_dir), &record, "前端热更索引")?;
    cleanup_stale_ui_bundles(app_data_dir, native_version, release.protocol_version);

    Ok(ResolvedUiBundle {
        version: record.version,
        dir: final_dir,
        confirmed: false,
    })
}
