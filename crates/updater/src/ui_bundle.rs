//! 跨端共享前端热更清单检查（`ui-latest.json` minisign 验签）、SHA-256 流式下载与原子安装激活。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use url::Url;

use crate::download::{
    CachedSha256Spec, ManifestCheckSpec, VerifiedDownloadSpec, check_manifest_update,
    stream_download_verified, verify_cached_file_in_dir,
};
use crate::download_part::{DownloadVerifier, StreamPartSpec};
use crate::mirror::{ProbeOutcome, UpdaterConfig, has_unsafe_path_str, is_allowed_release_asset};
pub use crate::ui_tar::install_ui_bundle_from_archive;
#[cfg(test)]
use crate::ui_tar::{extract_ui_tar_gz, parse_pax_path, parse_tar_size, validate_relative_entry};
use crate::util::{
    RegularFileError, STALE_TMP_MAX_AGE, is_metadata_stale, is_newer_version,
    open_regular_single_link, parse_semver, strip_v_prefix,
};
use crate::verify::{is_valid_sha256_hex, verify_minisign};

/// 整次下载总时长上限（续传后不再按源分别计时）。
const DOWNLOAD_MAX_DURATION: Duration = Duration::from_secs(1200);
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

/// 检查是否存在兼容当前原生宿主的新版共享前端热更包（`ui-latest.json` + `.sig`）。
pub async fn check_ui_update(
    req: UiCheckRequest<'_>,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<VerifiedUiRelease>, String> {
    parse_semver(req.native_version)?;
    parse_semver(req.effective_version)?;
    check_manifest_update(
        ManifestCheckSpec {
            repo: req.repo,
            manifest_file: "ui-latest.json",
            user_agent_version: req.effective_version,
            cfg,
        },
        |manifest_bytes, sig_bytes, prefix| {
            verify_and_parse_ui_manifest(&req, manifest_bytes, sig_bytes, prefix)
        },
        |release, winning_prefix| release.winning_prefix = winning_prefix,
    )
    .await
}

/// 将原生 `UpToDate` 结果与共享前端热更检查结果合并，正确保留两者的 `official_error`；
/// 当 `preserve_ui_error` 为真（存在待装 UI 缓存）时，UI 探测瞬时报错也按 `official_error` 保留，防止误清缓存。
pub fn merge_ui_check_outcome<P>(
    native_official_error: Option<String>,
    ui_result: Result<ProbeOutcome<VerifiedUiRelease>, String>,
    preserve_ui_error: bool,
    wrap_ui: impl FnOnce(VerifiedUiRelease) -> P,
) -> ProbeOutcome<P> {
    match ui_result {
        Ok(ProbeOutcome::Found {
            release,
            winning_prefix,
        }) => ProbeOutcome::Found {
            release: wrap_ui(release),
            winning_prefix,
        },
        Ok(ProbeOutcome::UpToDate {
            official_error: ui_official_error,
        }) => ProbeOutcome::UpToDate {
            official_error: native_official_error.or(ui_official_error),
        },
        Err(err) => {
            tracing::debug!(error = %err, "检查共享前端热更清单未命中，回落原生检查结果");
            ProbeOutcome::UpToDate {
                official_error: if preserve_ui_error {
                    native_official_error.or(Some(err))
                } else {
                    native_official_error
                },
            }
        }
    }
}

/// 优先检查原生更新；若原生已是最新则继续检查共享前端热更包并合并 `official_error`。
pub async fn check_native_then_ui<N, P, Fut>(
    native_check: Fut,
    ui_req: UiCheckRequest<'_>,
    cfg: &UpdaterConfig,
    preserve_ui_error: bool,
    wrap_native: impl FnOnce(N) -> P,
    wrap_ui: impl FnOnce(VerifiedUiRelease) -> P,
) -> Result<ProbeOutcome<P>, String>
where
    Fut: std::future::Future<Output = Result<ProbeOutcome<N>, String>>,
{
    match native_check.await {
        Ok(ProbeOutcome::Found {
            release,
            winning_prefix,
        }) => Ok(ProbeOutcome::Found {
            release: wrap_native(release),
            winning_prefix,
        }),
        Ok(ProbeOutcome::UpToDate { official_error }) => {
            let ui_result = check_ui_update(ui_req, cfg).await;
            Ok(merge_ui_check_outcome(
                official_error,
                ui_result,
                preserve_ui_error,
                wrap_ui,
            ))
        }
        Err(err) => Err(err),
    }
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

/// 校验缓存目录中已落盘的共享前端热更压缩包（防软链/硬链、定长与 SHA-256 校验）。
pub async fn verify_cached_ui_bundle(
    path: &Path,
    dest_dir: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> bool {
    verify_cached_file_in_dir(
        path,
        dest_dir,
        CachedSha256Spec {
            suffix: ".tar.gz",
            expected_sha256,
            expected_size,
            max_bytes: MAX_UI_ARCHIVE_BYTES,
            allow_unknown_size: false,
        },
    )
    .await
}

/// 清理超期未完成的 `.ui-*.part` 残片以及版本号不高于 `effective_version` 的历史 `MeshAgent-ui-v*.tar.gz` 归档。
pub(crate) async fn cleanup_stale_ui_archives(
    dest_dir: &Path,
    effective_version: &str,
    keep_file_name: Option<&str>,
) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let cur = parse_semver(effective_version).ok();
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep_file_name == Some(name.as_str()) {
            continue;
        }
        let path = entry.path();
        if name.starts_with(".ui-") && name.ends_with(".part") {
            if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
                && meta.file_type().is_file()
                && is_metadata_stale(&meta, now, STALE_TMP_MAX_AGE)
            {
                let _ = tokio::fs::remove_file(&path).await;
            }
            continue;
        }
        let Some(ver) = name
            .strip_prefix("MeshAgent-ui-v")
            .and_then(|rest| rest.strip_suffix(".tar.gz"))
        else {
            continue;
        };
        let stale = match (parse_semver(ver).ok(), &cur) {
            (Some(arch_ver), Some(cur_ver)) => arch_ver.cmp_precedence(cur_ver).is_le(),
            (None, _) => true,
            (Some(_), None) => false,
        };
        if stale {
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
    let final_path = target_ui_archive_path(dest_dir, &release.version)?;
    let keep_name = final_path.file_name().and_then(|n| n.to_str());
    cleanup_stale_ui_archives(dest_dir, effective_version, keep_name).await;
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

    let expected_sha = release.sha256.as_str();
    let nonce = PART_NONCE.fetch_add(1, Ordering::Relaxed);
    let part_path = dest_dir.join(format!(".ui-{}-{nonce}.part", std::process::id()));
    stream_download_verified(
        VerifiedDownloadSpec {
            url: &release.url,
            winning_prefix: release.winning_prefix.as_deref(),
            user_agent_version: effective_version,
            cfg,
            final_path: &final_path,
            part_path,
            part: StreamPartSpec {
                expected_size: Some(release.size),
                max_bytes: MAX_UI_ARCHIVE_BYTES,
                max_duration: DOWNLOAD_MAX_DURATION,
            },
        },
        DownloadVerifier::Sha256(expected_sha),
        on_progress,
    )
    .await
}

#[cfg(test)]
#[path = "ui_bundle_tests.rs"]
mod tests;
