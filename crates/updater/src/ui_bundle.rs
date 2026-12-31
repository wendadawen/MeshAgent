//! 跨端共享前端热更清单检查（`ui-latest.json` minisign 验签）、SHA-256 流式下载与原子安装激活。

#![deny(clippy::large_futures)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::http::{DOWNLOAD_READ_TIMEOUT, build_client, fetch_bounded};
use crate::mirror::{
    ProbeOutcome, UpdaterConfig, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, has_unsafe_path_str, is_allowed_release_asset, probe_check_attempts,
    system_proxy_url,
};
#[cfg(test)]
use crate::ui_tar::extract_ui_tar_gz;
pub use crate::ui_tar::install_ui_bundle_from_archive;
use crate::util::{
    RegularFileError, STALE_TMP_MAX_AGE, download_progress_pct, is_metadata_stale,
    is_newer_version, open_regular_single_link, parse_semver, strip_v_prefix, sync_parent_dir,
};
use crate::verify::{is_valid_sha256_hex, verify_file_sha256, verify_minisign};

const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
const DOWNLOAD_MAX_DURATION: Duration = Duration::from_secs(300);
const MAX_MANIFEST_BYTES: usize = 128 * 1024;
const MAX_SIG_BYTES: usize = 16 * 1024;
/// 共享前端热更归档大小上限（64 MiB，实际产物体积约 5 MiB）。
const MAX_UI_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

static PART_NONCE: AtomicU64 = AtomicU64::new(1);

/// 宿主平台类型：用于匹配 `ui-latest.json` 中对应端的最低原生宿主版本要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiPlatform {
    Desktop,
    Android,
}

/// 检查前端热更包时的调用上下文。
#[derive(Debug, Clone, Copy)]
pub struct UiCheckRequest<'a> {
    pub repo: &'a str,
    pub pubkey_base64: &'a str,
    pub platform: UiPlatform,
    pub native_version: &'a str,
    pub effective_version: &'a str,
    pub protocol_version: u16,
}

/// 已通过 minisign 验签与兼容性校验的共享前端热更包。
#[derive(Debug, Clone)]
pub struct VerifiedUiRelease {
    pub version: String,
    pub url: Url,
    pub sha256: String,
    pub size: u64,
    pub notes: Option<String>,
    pub protocol_version: u16,
    pub min_native_version: String,
    pub winning_prefix: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UiManifest {
    version: String,
    min_desktop_version: String,
    min_android_version: String,
    protocol_version: u16,
    url: String,
    sha256: String,
    size: u64,
    #[serde(default)]
    notes: Option<String>,
}

fn verify_and_parse_ui_manifest(
    req: &UiCheckRequest<'_>,
    manifest_bytes: &[u8],
    sig_bytes: &[u8],
    prefix: Option<&str>,
) -> Result<Option<VerifiedUiRelease>, String> {
    let sig_text = std::str::from_utf8(sig_bytes)
        .map_err(|_| "前端热更清单签名文件不是有效 UTF-8 文本".to_owned())?;
    if let Err(err) = verify_minisign(req.pubkey_base64, manifest_bytes, sig_text) {
        tracing::warn!(prefix = ?prefix, error = %err, "前端热更清单签名校验失败，切换下一个源");
        return Err(err);
    }
    let manifest: UiManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|err| format!("解析前端热更清单 JSON 失败: {err}"))?;
    let raw_url = manifest.url.trim();
    if has_unsafe_path_str(raw_url) {
        return Err("前端热更包地址包含非法路径转义".into());
    }
    let asset_url = Url::parse(raw_url).map_err(|err| format!("前端热更包地址无效: {err}"))?;
    if !is_allowed_release_asset(req.repo, &asset_url) {
        return Err("前端热更包地址不属于官方发布仓库".into());
    }
    if !is_valid_sha256_hex(&manifest.sha256) {
        return Err("前端热更清单缺少有效的 SHA-256 校验值".into());
    }
    if manifest.size == 0 || manifest.size > MAX_UI_ARCHIVE_BYTES {
        return Err("前端热更包大小超出安全范围".into());
    }
    let min_native_raw = match req.platform {
        UiPlatform::Desktop => manifest.min_desktop_version.trim(),
        UiPlatform::Android => manifest.min_android_version.trim(),
    };
    let min_native = parse_semver(min_native_raw)?;
    let cur_native = parse_semver(req.native_version)?;
    // 协议版本不匹配或原生宿主版本低于最低要求时，拒绝热更，交由原生整包更新处理。
    if manifest.protocol_version != req.protocol_version
        || cur_native.cmp_precedence(&min_native).is_lt()
    {
        return Ok(None);
    }
    if !is_newer_version(req.effective_version, &manifest.version)? {
        return Ok(None);
    }
    let notes = manifest
        .notes
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(Some(VerifiedUiRelease {
        version: strip_v_prefix(&manifest.version).to_owned(),
        url: asset_url,
        sha256: manifest.sha256.trim().to_ascii_lowercase(),
        size: manifest.size,
        notes,
        protocol_version: manifest.protocol_version,
        min_native_version: strip_v_prefix(min_native_raw).to_owned(),
        winning_prefix: prefix.map(str::to_owned),
    }))
}

struct UiCheckCtx<'a> {
    req: UiCheckRequest<'a>,
    manifest_origin: &'a Url,
    sig_origin: &'a Url,
    proxy: Option<&'a Url>,
}

/// 检查是否存在兼容当前原生宿主的新版共享前端热更包（`ui-latest.json` + `.sig`）。
pub async fn check_ui_update(
    req: UiCheckRequest<'_>,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<VerifiedUiRelease>, String> {
    parse_semver(req.native_version)?;
    parse_semver(req.effective_version)?;
    let manifest_origin = Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/ui-latest.json",
        req.repo
    ))
    .map_err(|err| format!("构造前端热更清单地址失败: {err}"))?;
    let sig_origin = Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/ui-latest.json.sig",
        req.repo
    ))
    .map_err(|err| format!("构造前端热更签名地址失败: {err}"))?;
    let proxy = system_proxy_url();
    let attempts = build_check_attempts(cfg, proxy.is_some());
    let ctx = UiCheckCtx {
        req,
        manifest_origin: &manifest_origin,
        sig_origin: &sig_origin,
        proxy: proxy.as_ref(),
    };
    let ctx_ref = &ctx;
    let mut outcome = probe_check_attempts(attempts, |prefix, use_proxy| async move {
        try_check_ui_source(ctx_ref, prefix.as_deref(), use_proxy).await
    })
    .await?;
    if let ProbeOutcome::Found {
        ref mut release,
        ref winning_prefix,
    } = outcome
    {
        release.winning_prefix = winning_prefix.clone();
    }
    Ok(outcome)
}

async fn try_check_ui_source(
    ctx: &UiCheckCtx<'_>,
    prefix: Option<&str>,
    use_proxy: bool,
) -> Result<Option<VerifiedUiRelease>, String> {
    let client = build_client(
        prefix,
        use_proxy.then_some(ctx.proxy).flatten(),
        Some(CHECK_TIMEOUT),
        ctx.req.effective_version,
    )?;
    let manifest_url = apply_mirror_prefix(prefix, ctx.manifest_origin);
    let sig_url = apply_mirror_prefix(prefix, ctx.sig_origin);
    let manifest_bytes = fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES).await?;
    let sig_bytes = fetch_bounded(&client, &sig_url, MAX_SIG_BYTES).await?;
    verify_and_parse_ui_manifest(&ctx.req, &manifest_bytes, &sig_bytes, prefix)
}

fn target_ui_archive_path(dest_dir: &Path, version: &str) -> Result<PathBuf, String> {
    parse_semver(version)?;
    let safe_ver = strip_v_prefix(version).replace('+', ".");
    if safe_ver.is_empty()
        || safe_ver.contains(['/', '\\'])
        || safe_ver.contains("..")
        || safe_ver.starts_with('.')
    {
        return Err("前端热更版本号包含非法文件名字符".into());
    }
    Ok(dest_dir.join(format!("MeshAgent-ui-v{safe_ver}.tar.gz")))
}

struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// 校验缓存目录中已落盘的共享前端热更压缩包（防软链/硬链、定长与 SHA-256 校验）。
pub async fn verify_cached_ui_bundle(
    path: &Path,
    dest_dir: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> bool {
    let expected_sha256 = expected_sha256.trim().to_owned();
    if !is_valid_sha256_hex(&expected_sha256)
        || expected_size == 0
        || expected_size > MAX_UI_ARCHIVE_BYTES
    {
        return false;
    }
    let path_owned = path.to_path_buf();
    let dir_owned = dest_dir.to_path_buf();
    let Ok(true) = tokio::task::spawn_blocking(move || {
        let Ok(canon_dir) = fs::canonicalize(&dir_owned) else {
            return false;
        };
        let Some(parent) = path_owned.parent() else {
            return false;
        };
        let Ok(canon_parent) = fs::canonicalize(parent) else {
            return false;
        };
        canon_parent.starts_with(&canon_dir)
            && path_owned
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".tar.gz"))
    })
    .await
    else {
        return false;
    };
    let Ok((mut file, meta)) = open_regular_single_link(path).await else {
        return false;
    };
    meta.len() == expected_size && verify_file_sha256(&mut file, &expected_sha256).await
}

async fn sweep_stale_ui_parts(dest_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".ui-") || !name.ends_with(".part") {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
            && meta.file_type().is_file()
            && is_metadata_stale(&meta, now, STALE_TMP_MAX_AGE)
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

/// 流式下载并按清单 SHA-256 核验共享前端热更压缩包，验签落盘后返回本地路径。
pub async fn download_verified_ui_bundle<F>(
    release: &VerifiedUiRelease,
    effective_version: &str,
    cfg: &UpdaterConfig,
    dest_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    if !is_allowed_release_asset(crate::github_repo(), &release.url) {
        return Err("前端热更包地址必须是受信任的官方 GitHub Release HTTPS 资产地址".into());
    }
    if !is_newer_version(effective_version, &release.version)? {
        return Err(format!(
            "拒绝下载非升级版本前端热更包（当前 `{effective_version}`，目标 `{}`）",
            release.version
        ));
    }
    if !is_valid_sha256_hex(&release.sha256)
        || release.size == 0
        || release.size > MAX_UI_ARCHIVE_BYTES
    {
        return Err("前端热更清单校验元数据无效".into());
    }
    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|err| format!("创建更新缓存目录失败: {err}"))?;
    sweep_stale_ui_parts(dest_dir).await;
    let final_path = target_ui_archive_path(dest_dir, &release.version)?;
    if verify_cached_ui_bundle(&final_path, dest_dir, &release.sha256, release.size).await {
        on_progress(100);
        return Ok(final_path);
    }
    match open_regular_single_link(&final_path).await {
        Ok(_) | Err(RegularFileError::Unsafe(_)) => {
            let _ = tokio::fs::remove_file(&final_path).await;
        }
        Err(RegularFileError::NotFound | RegularFileError::Io(_)) => {}
    }

    let proxy = system_proxy_url();
    let attempts = build_download_attempts(
        release.winning_prefix.as_deref(),
        cfg,
        proxy.is_some(),
        &release.url,
    );
    let mut last_error = String::from("下载前端热更包失败");
    let mut last_emitted_pct = None;
    let mut emit_progress = |pct: u64| {
        if last_emitted_pct != Some(pct) {
            last_emitted_pct = Some(pct);
            on_progress(pct);
        }
    };

    for (url, prefix, use_proxy) in attempts {
        let nonce = PART_NONCE.fetch_add(1, Ordering::Relaxed);
        let part_path = dest_dir.join(format!(".ui-{}-{nonce}.part", std::process::id()));
        let mut part_guard = PartFileGuard::new(part_path.clone());
        let client = match build_client(
            prefix.as_deref(),
            use_proxy.then_some(proxy.as_ref()).flatten(),
            None,
            effective_version,
        ) {
            Ok(c) => c,
            Err(err) => {
                part_guard.disarm();
                last_error = err;
                continue;
            }
        };
        emit_progress(0);
        match stream_download_ui_and_hash(
            &client,
            &url,
            &part_path,
            release.size,
            &mut emit_progress,
        )
        .await
        {
            Ok(actual_sha) if actual_sha.eq_ignore_ascii_case(&release.sha256) => {
                if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    part_guard.disarm();
                    return Err(format!("原子落盘前端热更包失败: {err}"));
                }
                part_guard.disarm();
                sync_parent_dir(&final_path).await;
                emit_progress(100);
                return Ok(final_path);
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                part_guard.disarm();
                last_error = "前端热更包完整性校验失败（SHA-256 不匹配）".into();
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                part_guard.disarm();
                last_error = err;
            }
        }
    }
    Err(last_error)
}

async fn stream_download_ui_and_hash<F>(
    client: &reqwest::Client,
    url: &Url,
    part_path: &Path,
    expected_size: u64,
    on_progress: &mut F,
) -> Result<String, String>
where
    F: FnMut(u64),
{
    let resp = tokio::time::timeout(DOWNLOAD_READ_TIMEOUT, client.get(url.clone()).send())
        .await
        .map_err(|_| "下载前端热更包响应超时".to_owned())?
        .map_err(|err| format!("下载前端热更包请求失败: {err}"))?;
    if resp.status() != reqwest::StatusCode::OK {
        return Err(format!("下载源返回 HTTP {}", resp.status().as_u16()));
    }
    if let Some(len) = resp.content_length()
        && len != expected_size
    {
        return Err(format!(
            "前端热更包大小与签名清单不匹配（预期 {expected_size} 字节，响应 {len} 字节）"
        ));
    }
    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = open_opts
        .open(part_path)
        .await
        .map_err(|err| format!("创建临时前端热更包失败: {err}"))?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_percent = 0u64;
    let deadline = tokio::time::Instant::now() + DOWNLOAD_MAX_DURATION;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err("下载前端热更包超时".into());
        }
        let step = (deadline - now).min(DOWNLOAD_READ_TIMEOUT);
        let next = tokio::time::timeout(step, stream.next())
            .await
            .map_err(|_| "读取前端热更包分块超时".to_owned())?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("读取前端热更包数据失败: {err}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > expected_size {
            return Err("前端热更包大小超出签名清单预期".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("写入临时前端热更包失败: {err}"))?;
        if let Some(pct) = download_progress_pct(downloaded, expected_size) {
            let bounded = pct.min(99);
            if bounded > last_percent {
                last_percent = bounded;
                on_progress(bounded);
            }
        }
    }
    if downloaded != expected_size {
        return Err(format!(
            "前端热更包下载不完整（预期 {expected_size} 字节，实际 {downloaded} 字节）"
        ));
    }
    file.sync_all()
        .await
        .map_err(|err| format!("同步临时前端热更包失败: {err}"))?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
#[path = "ui_bundle_tests.rs"]
mod tests;
