//! 桌面端更新清单检查（`latest.json`）与 minisign 预哈希验签下载（零整包堆内存占用）。

#![deny(clippy::large_futures)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use url::Url;

#[cfg(test)]
use crate::download::{MAX_MANIFEST_BYTES, MAX_SIG_BYTES};
use crate::download::{
    ManifestCheckSpec, VerifiedDownloadSpec, check_manifest_update, stream_download_verified,
};
#[cfg(test)]
use crate::download_part::PartFileGuard;
use crate::download_part::{DownloadVerifier, StreamPartSpec};
#[cfg(test)]
use crate::download_race::{
    DownloadCandidate, RaceDownloadOpts, stream_download_candidates_verified,
};
#[cfg(test)]
use crate::http::{build_client, fetch_bounded};
use crate::mirror::{ProbeOutcome, UpdaterConfig, has_unsafe_path_str, is_allowed_release_asset};
use crate::util::{
    RegularFileError, STALE_TMP_MAX_AGE, is_metadata_stale, is_newer_version,
    open_regular_single_link, parse_semver, strip_v_prefix,
};
use crate::verify::{decode_minisign_pair, verify_file_minisign, verify_minisign};
#[cfg(test)]
use tokio::io::AsyncWriteExt;

/// 整次下载总时长上限（续传后不再按源分别计时）。
const DOWNLOAD_MAX_DURATION: Duration = Duration::from_secs(3600);
/// 桌面端 Electron 更新归档上限（512 MiB，覆盖内置 Chromium 归档与未来增量空间）。
const MAX_DESKTOP_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

static PART_NONCE: AtomicU64 = AtomicU64::new(0);

/// 当前编译目标对应的 `latest.json` 平台键名。
pub fn current_desktop_platform() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "windows", not(target_arch = "aarch64")))]
    {
        "windows-x86_64"
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "unsupported"
    }
}

/// 已通过清单校验与仓库路径白名单锁定的待下载桌面端发布包。
#[derive(Debug, Clone)]
pub struct VerifiedDesktopRelease {
    pub version: String,
    pub url: Url,
    pub signature: String,
    pub size: Option<u64>,
    pub notes: Option<String>,
    pub protocol_version: Option<u16>,
    pub winning_prefix: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DesktopManifest {
    version: String,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    protocol_version: Option<u16>,
    #[serde(default)]
    platforms: HashMap<String, DesktopPlatformEntry>,
}

#[derive(Debug, Deserialize)]
struct DesktopPlatformEntry {
    url: String,
    signature: String,
    size: Option<u64>,
}

fn parse_desktop_manifest(
    repo: &str,
    platform: &str,
    pubkey_base64: &str,
    current_version: &str,
    manifest_bytes: &[u8],
    prefix: Option<&str>,
) -> Result<Option<VerifiedDesktopRelease>, String> {
    let manifest: DesktopManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|err| format!("解析桌面更新清单 JSON 失败: {err}"))?;
    if !is_newer_version(current_version, &manifest.version)? {
        return Ok(None);
    }
    let Some(entry) = manifest.platforms.get(platform) else {
        return Err(format!("更新清单未包含当前平台 {platform} 的发布包"));
    };
    let raw_url = entry.url.trim();
    if has_unsafe_path_str(raw_url) {
        return Err("更新清单中的安装包地址包含非法路径转义".into());
    }
    let asset_url = Url::parse(raw_url).map_err(|err| format!("安装包地址无效: {err}"))?;
    if !is_allowed_release_asset(repo, &asset_url) {
        return Err("更新清单中的安装包地址不属于官方发布仓库".into());
    }
    if entry
        .size
        .is_some_and(|size| size == 0 || size > MAX_DESKTOP_ARCHIVE_BYTES)
    {
        return Err("更新清单中的安装包大小无效".into());
    }
    let sig = entry.signature.trim();
    if sig.is_empty() {
        return Err("更新清单缺少安装包签名".into());
    }
    // 提前校验公钥与签名语法及密钥 ID，尽早拒绝被篡改或伪造的镜像清单。
    let (pk, decoded_sig) = decode_minisign_pair(pubkey_base64, sig)?;
    pk.verify_stream(&decoded_sig)
        .map_err(|err| format!("更新清单签名元数据无效: {err}"))?;
    let notes = manifest
        .notes
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(Some(VerifiedDesktopRelease {
        version: strip_v_prefix(&manifest.version).to_owned(),
        url: asset_url,
        signature: sig.to_owned(),
        size: entry.size,
        notes,
        protocol_version: manifest.protocol_version,
        winning_prefix: prefix.map(str::to_owned),
    }))
}

fn verify_and_parse_desktop_manifest(
    repo: &str,
    platform: &str,
    pubkey_base64: &str,
    current_version: &str,
    manifest_bytes: &[u8],
    sig_bytes: &[u8],
    prefix: Option<&str>,
) -> Result<Option<VerifiedDesktopRelease>, String> {
    let sig_text = std::str::from_utf8(sig_bytes)
        .map_err(|_| "桌面更新清单签名文件不是有效 UTF-8 文本".to_owned())?;
    if let Err(err) = verify_minisign(pubkey_base64, manifest_bytes, sig_text) {
        tracing::warn!(prefix = ?prefix, error = %err, "桌面更新清单签名校验失败，拒绝该源并切换下一个");
        return Err(err);
    }
    parse_desktop_manifest(
        repo,
        platform,
        pubkey_base64,
        current_version,
        manifest_bytes,
        prefix,
    )
}

/// 检查桌面端是否有新版本：同步拉取 `latest.json` 与 `latest.json.sig`，先校验整份清单 minisign 签名再解析字段。
pub async fn check_desktop_update(
    repo: &str,
    pubkey_base64: &str,
    current_version: &str,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<VerifiedDesktopRelease>, String> {
    parse_semver(current_version)?;
    let platform = current_desktop_platform();
    check_manifest_update(
        ManifestCheckSpec {
            repo,
            manifest_file: "latest.json",
            user_agent_version: current_version,
            cfg,
        },
        |manifest_bytes, sig_bytes, prefix| {
            verify_and_parse_desktop_manifest(
                repo,
                platform,
                pubkey_base64,
                current_version,
                manifest_bytes,
                sig_bytes,
                prefix,
            )
        },
        |release, winning_prefix| release.winning_prefix = winning_prefix,
    )
    .await
}

/// 对缓存目录中已落盘的常规单链接桌面更新包执行流式 minisign 验签。
pub async fn verify_cached_desktop_archive(
    path: &Path,
    pubkey_base64: &str,
    signature_raw: &str,
    expected_size: Option<u64>,
) -> bool {
    let Ok((mut file, meta)) = open_regular_single_link(path).await else {
        return false;
    };
    if meta.len() == 0
        || meta.len() > MAX_DESKTOP_ARCHIVE_BYTES
        || expected_size.is_some_and(|size| size != meta.len())
    {
        return false;
    }
    verify_file_minisign(&mut file, pubkey_base64, signature_raw)
        .await
        .is_ok()
}

/// 按安全文件名生成目标缓存路径，防止版本号包含路径分隔符或遍历片段。
fn target_archive_path(dest_dir: &Path, version: &str) -> Result<PathBuf, String> {
    parse_semver(version)?;
    let safe_ver = strip_v_prefix(version).replace('+', ".");
    if safe_ver.is_empty()
        || safe_ver.contains(['/', '\\'])
        || safe_ver.contains("..")
        || safe_ver.starts_with('.')
    {
        return Err("更新版本号包含非法文件名字符".into());
    }
    Ok(dest_dir.join(format!("MeshAgent-v{safe_ver}.app.tar.gz")))
}

/// 判定 `.desktop-{pid}-{nonce}.part` 是否属于本组件命名范围（含同 PID 复用残留）；陈旧性统一由 `STALE_TMP_MAX_AGE` 决定。
fn is_stale_desktop_part_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix(".desktop-")
        .and_then(|rest| rest.strip_suffix(".part"))
    else {
        return false;
    };
    let Some((pid, nonce)) = stem.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(pid) && digits(nonce)
}

async fn sweep_stale_parts(dest_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_stale_desktop_part_name(&name) {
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

/// 下载桌面端更新归档并校验 minisign 预哈希签名；验签通过后原子发布到缓存目录。
pub async fn download_verified_desktop_archive<F>(
    release: &VerifiedDesktopRelease,
    pubkey_base64: &str,
    current_version: &str,
    cfg: &UpdaterConfig,
    dest_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    if !is_allowed_release_asset(crate::github_repo(), &release.url) {
        return Err("安装包下载地址必须是受信任的官方 GitHub Release HTTPS 资产地址".into());
    }
    if !is_newer_version(current_version, &release.version)? {
        return Err(format!(
            "拒绝下载非升级版本安装包（当前 `{current_version}`，目标 `{}`）",
            release.version
        ));
    }
    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|err| format!("创建更新缓存目录失败: {err}"))?;
    sweep_stale_parts(dest_dir).await;
    let final_path = target_archive_path(dest_dir, &release.version)?;

    // 若本地缓存已存在且通过 minisign 验签，直接复用。
    if verify_cached_desktop_archive(&final_path, pubkey_base64, &release.signature, release.size)
        .await
    {
        on_progress(100);
        return Ok(final_path);
    }
    match open_regular_single_link(&final_path).await {
        Ok(_) | Err(RegularFileError::Unsafe(_)) => {
            let _ = tokio::fs::remove_file(&final_path).await;
        }
        Err(RegularFileError::NotFound | RegularFileError::Io(_)) => {}
    }

    let sig = release.signature.as_str();
    let nonce = PART_NONCE.fetch_add(1, Ordering::Relaxed);
    let part_path = dest_dir.join(format!(".desktop-{}-{nonce}.part", std::process::id()));
    stream_download_verified(
        VerifiedDownloadSpec {
            url: &release.url,
            winning_prefix: release.winning_prefix.as_deref(),
            user_agent_version: current_version,
            cfg,
            final_path: &final_path,
            part_path,
            part: StreamPartSpec {
                expected_size: release.size,
                max_bytes: MAX_DESKTOP_ARCHIVE_BYTES,
                max_duration: DOWNLOAD_MAX_DURATION,
            },
        },
        DownloadVerifier::Minisign {
            pubkey_base64,
            signature_raw: sig,
        },
        on_progress,
    )
    .await
}

#[cfg(test)]
async fn stream_download_and_verify<F: FnMut(u64)>(
    client: &reqwest::Client,
    url: &Url,
    final_path: &Path,
    pubkey_base64: &str,
    signature_raw: &str,
    on_progress: F,
) -> Result<PathBuf, String> {
    stream_download_candidates_verified(
        vec![DownloadCandidate {
            url: url.clone(),
            client: client.clone(),
        }],
        final_path,
        final_path.with_extension("part"),
        RaceDownloadOpts::new(StreamPartSpec {
            expected_size: None,
            max_bytes: MAX_DESKTOP_ARCHIVE_BYTES,
            max_duration: DOWNLOAD_MAX_DURATION,
        }),
        DownloadVerifier::Minisign {
            pubkey_base64,
            signature_raw,
        },
        on_progress,
    )
    .await
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
