//! Android 更新清单检查（强制 minisign 验签）与 APK 有界流式下载（SHA-256 校验 + 旧包清理）。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use url::Url;

use crate::download::{
    CachedSha256Spec, ManifestCheckSpec, VerifiedDownloadSpec, check_manifest_update,
    stream_download_verified, verify_cached_file_in_dir,
};
use crate::download_part::{DownloadVerifier, StreamPartSpec};
#[cfg(test)]
use crate::http::{
    MAX_REDIRECTS, build_client_with_no_proxy, decide_redirect, fetch_bounded, shared_rustls_config,
};
use crate::mirror::{ProbeOutcome, UpdaterConfig, is_allowed_release_asset};
use crate::util::{
    RegularFileError, STALE_TMP_MAX_AGE, is_metadata_stale, is_newer_version,
    open_regular_single_link, parse_semver, strip_v_prefix,
};
use crate::verify::{is_valid_sha256_hex, verify_android_manifest, verify_file_sha256};
#[cfg(test)]
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use tokio::io::AsyncWriteExt;

/// 整次下载总时长上限（续传后不再按源分别计时）。
const DOWNLOAD_MAX_DURATION: Duration = Duration::from_secs(3600);
const MAX_APK_BYTES: u64 = 256 * 1024 * 1024;

/// 已通过 minisign 验签与仓库路径锁定的待安装 Android 发布包。
#[derive(Debug, Clone)]
pub struct VerifiedAndroidRelease {
    pub version: String,
    pub url: Url,
    pub sha256: String,
    pub size: u64,
    pub notes: Option<String>,
    pub winning_prefix: Option<String>,
}

/// 检查 Android 是否有新版本：同步拉取 `android-latest.json` 与 `.sig` 并完成 minisign 验签。
pub async fn check_android_update(
    repo: &str,
    pubkey_base64: &str,
    current_version: &str,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<VerifiedAndroidRelease>, String> {
    parse_semver(current_version)?;
    check_manifest_update(
        ManifestCheckSpec {
            repo,
            manifest_file: "android-latest.json",
            user_agent_version: current_version,
            cfg,
        },
        |manifest_bytes, sig_bytes, prefix| {
            verify_android_manifest(
                repo,
                pubkey_base64,
                current_version,
                manifest_bytes,
                sig_bytes.to_vec(),
                prefix,
            )
        },
        |release, winning_prefix| release.winning_prefix = winning_prefix,
    )
    .await
}

/// 校验已落盘的 Android APK 缓存文件：
/// 拦截目录逃逸、非 `.apk` 后缀、软链/硬链、空文件与大小不匹配（`expected_size == 0` 跳过定长比较），并流式校验 SHA-256。
pub async fn verify_cached_apk(
    path: &Path,
    dest_dir: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> bool {
    verify_cached_file_in_dir(
        path,
        dest_dir,
        CachedSha256Spec {
            suffix: ".apk",
            expected_sha256,
            expected_size,
            max_bytes: MAX_APK_BYTES,
            allow_unknown_size: true,
        },
    )
    .await
}

/// 下载并流式校验 APK SHA-256，返回已落盘可安装的本地 APK 路径。
pub async fn download_verified_apk<F>(
    release: &VerifiedAndroidRelease,
    current_version: &str,
    cfg: &UpdaterConfig,
    dest_dir: &Path,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    if !is_allowed_release_asset(crate::github_repo(), &release.url) {
        return Err("安装包下载地址必须是受信任的官方 GitHub Release HTTPS 资产地址".into());
    }
    download_verified_apk_inner(release, current_version, cfg, dest_dir, on_progress).await
}

async fn download_verified_apk_inner<F>(
    release: &VerifiedAndroidRelease,
    current_version: &str,
    cfg: &UpdaterConfig,
    dest_dir: &Path,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    static PART_SEQ: AtomicU64 = AtomicU64::new(1);
    if !is_newer_version(current_version, &release.version)? {
        return Err(format!(
            "拒绝下载非升级版本安装包（当前 `{current_version}`，目标 `{}`）",
            release.version
        ));
    }
    let normalized_version = strip_v_prefix(&release.version);
    let expected_sha256 = release.sha256.trim();
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("更新清单缺少有效的 SHA-256 校验值".into());
    }
    if release.size > MAX_APK_BYTES {
        return Err("安装包超出安全大小上限".into());
    }
    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|err| format!("创建更新缓存目录失败: {err}"))?;
    cleanup_stale_apks(dest_dir, current_version).await;

    let final_path = dest_dir.join(format!("MeshAgent-{normalized_version}.apk"));
    if final_path.parent() != Some(dest_dir) {
        return Err("安装包目标文件名非法".into());
    }
    match open_regular_single_link(&final_path).await {
        Ok((mut cached_file, meta)) => {
            let cached_size_ok = release.size == 0 || meta.len() == release.size;
            if cached_size_ok && verify_file_sha256(&mut cached_file, expected_sha256).await {
                on_progress(100);
                return Ok(final_path);
            }
            drop(cached_file);
            let _ = tokio::fs::remove_file(&final_path).await;
        }
        Err(RegularFileError::NotFound) => {}
        Err(RegularFileError::Unsafe(reason)) => {
            return Err(format!("更新缓存安装包不安全，已拒绝使用: {reason}"));
        }
        Err(RegularFileError::Io(err)) => {
            tracing::warn!(path = %final_path.display(), error = %err, "读取更新缓存文件元数据失败，尝试清理后重新下载");
            let _ = tokio::fs::remove_file(&final_path).await;
        }
    }

    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let part_path = dest_dir.join(format!(
        "MeshAgent-{normalized_version}.{}.{seq}.apk.part",
        std::process::id()
    ));
    stream_download_verified(
        VerifiedDownloadSpec {
            url: &release.url,
            winning_prefix: release.winning_prefix.as_deref(),
            user_agent_version: current_version,
            cfg,
            final_path: &final_path,
            part_path,
            part: StreamPartSpec {
                expected_size: (release.size > 0).then_some(release.size),
                max_bytes: MAX_APK_BYTES,
                max_duration: DOWNLOAD_MAX_DURATION,
            },
        },
        DownloadVerifier::Sha256(expected_sha256),
        on_progress,
    )
    .await
}

/// 清理超期未完成的 `.part` 临时文件（含旧格式与同 PID 复用残留）以及版本号不高于当前已装版本的旧 APK。
/// 与 `util::cleanup_stale_tmps` 对齐，仅按 `STALE_TMP_MAX_AGE` 判断陈旧性，保留宽限期内的在途分片避免并发下载互删。
pub async fn cleanup_stale_apks(dest_dir: &Path, current_version: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let cur = parse_semver(current_version).ok();
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".part") {
            let is_stale = is_stale_part_file(&name)
                && entry.metadata().await.ok().is_some_and(|meta| {
                    meta.file_type().is_file() && is_metadata_stale(&meta, now, STALE_TMP_MAX_AGE)
                });
            if is_stale {
                let _ = tokio::fs::remove_file(&path).await;
            }
            continue;
        }
        let Some(ver) = name
            .strip_prefix("MeshAgent-")
            .and_then(|rest| rest.strip_suffix(".apk"))
        else {
            continue;
        };
        let stale = match (parse_semver(ver).ok(), &cur) {
            (Some(apk_ver), Some(cur_ver)) => apk_ver.cmp_precedence(cur_ver).is_le(),
            (None, _) => true,
            (Some(_), None) => false,
        };
        if stale {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

/// 判定 `.part` 临时包是否属于本组件命名范围（`MeshAgent-*.apk.part`），含旧格式与同 PID 复用残留；绝不误删无关 `.part` 文件。
fn is_stale_part_file(name: &str) -> bool {
    name.strip_prefix("MeshAgent-")
        .and_then(|rest| rest.strip_suffix(".apk.part"))
        .is_some()
}

#[cfg(test)]
#[path = "android_guard_tests.rs"]
mod guard_tests;

#[cfg(test)]
#[path = "android_tests.rs"]
mod tests;
