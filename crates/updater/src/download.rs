//! 桌面端、Android 与前端热更共用的清单探测、缓存核验与多源下载入口。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use url::Url;

use crate::download_part::{DownloadVerifier, StreamPartSpec};
use crate::download_race::{
    DownloadCandidate, RaceDownloadOpts, stream_download_candidates_verified,
};
use crate::http::{build_client, fetch_bounded};
use crate::mirror::{
    ProbeOutcome, UpdaterConfig, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, probe_check_attempts, system_proxy_url,
};
use crate::util::open_regular_single_link;
use crate::verify::{is_valid_sha256_hex, verify_file_sha256};

pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
pub(crate) const MAX_MANIFEST_BYTES: usize = 128 * 1024;
pub(crate) const MAX_SIG_BYTES: usize = 16 * 1024;

/// 清单检查公共参数（统一桌面端 `latest.json`、Android `android-latest.json` 与前端 `ui-latest.json`）。
pub(crate) struct ManifestCheckSpec<'a> {
    pub(crate) repo: &'a str,
    pub(crate) manifest_file: &'a str,
    pub(crate) user_agent_version: &'a str,
    pub(crate) cfg: &'a UpdaterConfig,
}

/// 逐源拉取 `{manifest_file}` 与 `{manifest_file}.sig` 并交给调用方验签解析，统一回填优胜镜像前缀。
pub(crate) async fn check_manifest_update<T, F, S>(
    spec: ManifestCheckSpec<'_>,
    parse: F,
    set_winning_prefix: S,
) -> Result<ProbeOutcome<T>, String>
where
    F: Fn(&[u8], &[u8], Option<&str>) -> Result<Option<T>, String>,
    S: FnOnce(&mut T, Option<String>),
{
    let manifest_origin = Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/{}",
        spec.repo, spec.manifest_file
    ))
    .map_err(|err| format!("构造更新清单地址失败: {err}"))?;
    let sig_origin = Url::parse(&format!(
        "https://github.com/{}/releases/latest/download/{}.sig",
        spec.repo, spec.manifest_file
    ))
    .map_err(|err| format!("构造更新清单签名地址失败: {err}"))?;

    let proxy = system_proxy_url();
    let attempts = build_check_attempts(spec.cfg, proxy.is_some());
    let proxy_ref = proxy.as_ref();
    let manifest_ref = &manifest_origin;
    let sig_ref = &sig_origin;
    let parse_ref = &parse;
    let ua_ver = spec.user_agent_version;

    let mut outcome = probe_check_attempts(attempts, |prefix, use_proxy| async move {
        let client = build_client(
            prefix.as_deref(),
            use_proxy.then_some(proxy_ref).flatten(),
            Some(CHECK_TIMEOUT),
            ua_ver,
        )?;
        let manifest_url = apply_mirror_prefix(prefix.as_deref(), manifest_ref);
        let sig_url = apply_mirror_prefix(prefix.as_deref(), sig_ref);
        let (manifest_bytes, sig_bytes) = tokio::try_join!(
            fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES),
            fetch_bounded(&client, &sig_url, MAX_SIG_BYTES),
        )?;
        parse_ref(&manifest_bytes, &sig_bytes, prefix.as_deref())
    })
    .await?;

    if let ProbeOutcome::Found {
        ref mut release,
        ref winning_prefix,
    } = outcome
    {
        set_winning_prefix(release, winning_prefix.clone());
    }
    Ok(outcome)
}

/// 缓存文件 SHA-256 核验规格。
pub(crate) struct CachedSha256Spec<'a> {
    pub(crate) suffix: &'a str,
    pub(crate) expected_sha256: &'a str,
    pub(crate) expected_size: u64,
    pub(crate) max_bytes: u64,
    pub(crate) allow_unknown_size: bool,
}

/// 校验缓存目录内已落盘的常规单链接文件（防目录逃逸、后缀校验、防软链/硬链、定长与 SHA-256 核验）。
pub(crate) async fn verify_cached_file_in_dir(
    path: &Path,
    dest_dir: &Path,
    spec: CachedSha256Spec<'_>,
) -> bool {
    let expected_sha256 = spec.expected_sha256.trim().to_owned();
    if !is_valid_sha256_hex(&expected_sha256)
        || spec.expected_size > spec.max_bytes
        || (!spec.allow_unknown_size && spec.expected_size == 0)
    {
        return false;
    }
    let path_owned = path.to_path_buf();
    let dir_owned = dest_dir.to_path_buf();
    let suffix = spec.suffix.to_ascii_lowercase();
    let Ok(true) = tokio::task::spawn_blocking(move || {
        let Ok(canon_dir) = std::fs::canonicalize(&dir_owned) else {
            return false;
        };
        let Some(parent) = path_owned.parent() else {
            return false;
        };
        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
            return false;
        };
        if !canon_parent.starts_with(&canon_dir) {
            return false;
        }
        path_owned
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                let lower = n.to_ascii_lowercase();
                lower.ends_with(&suffix) && lower.len() > suffix.len()
            })
    })
    .await
    else {
        return false;
    };
    let Ok((mut file, meta)) = open_regular_single_link(path).await else {
        return false;
    };
    let size_ok = meta.len() > 0 && (spec.expected_size == 0 || meta.len() == spec.expected_size);
    size_ok && verify_file_sha256(&mut file, &expected_sha256).await
}

/// 多源流式下载参数。
pub(crate) struct VerifiedDownloadSpec<'a> {
    pub(crate) url: &'a Url,
    pub(crate) winning_prefix: Option<&'a str>,
    pub(crate) user_agent_version: &'a str,
    pub(crate) cfg: &'a UpdaterConfig,
    pub(crate) final_path: &'a Path,
    pub(crate) part_path: PathBuf,
    pub(crate) part: StreamPartSpec,
}

/// 并行测速选源下载（中断自动续传）、校验并原子落盘至 `final_path`；失败或被取消时自动清理 `.part` 残片。
pub(crate) async fn stream_download_verified<F>(
    spec: VerifiedDownloadSpec<'_>,
    verifier: DownloadVerifier<'_>,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    let proxy = system_proxy_url();
    let attempts =
        build_download_attempts(spec.winning_prefix, spec.cfg, proxy.is_some(), spec.url);
    let mut candidates = Vec::with_capacity(attempts.len());
    let mut last_error = String::from("下载安装包失败");
    for (url, prefix, use_proxy) in attempts {
        let active_proxy = use_proxy.then_some(proxy.as_ref()).flatten();
        match build_client(
            prefix.as_deref(),
            active_proxy,
            None,
            spec.user_agent_version,
        ) {
            Ok(client) => candidates.push(DownloadCandidate { url, client }),
            Err(err) => last_error = err,
        }
    }
    if candidates.is_empty() {
        return Err(last_error);
    }
    stream_download_candidates_verified(
        candidates,
        spec.final_path,
        spec.part_path,
        RaceDownloadOpts::new(spec.part),
        verifier,
        on_progress,
    )
    .await
}
