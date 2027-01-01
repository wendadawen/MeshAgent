//! 桌面端、Android 与前端热更共用的清单探测、流式校验下载、缓存核验与 `.part` RAII 清理守卫。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::download_race::{
    DownloadCandidate, LowSpeedPolicy, LowSpeedWatch, OpenDownload, RaceConfig, RaceDownloadOpts,
    stream_download_candidates_verified,
};
use crate::http::{DOWNLOAD_READ_TIMEOUT, build_client, fetch_bounded};
use crate::mirror::{
    ProbeOutcome, UpdaterConfig, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, probe_check_attempts, system_proxy_url,
};
use crate::util::{download_progress_pct, open_regular_single_link};
use crate::verify::{is_valid_sha256_hex, verify_file_sha256};

pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
pub(crate) const MAX_MANIFEST_BYTES: usize = 128 * 1024;
pub(crate) const MAX_SIG_BYTES: usize = 16 * 1024;

/// 临时 `.part` 分片文件 RAII 清理守卫：下载 Future 被取消或异常退出时自动删除残片。
pub(crate) struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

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
        let manifest_bytes = fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES).await?;
        let sig_bytes = fetch_bounded(&client, &sig_url, MAX_SIG_BYTES).await?;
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

/// 流式下载边下边校验模式（支持 SHA-256 与 minisign 预哈希流式验签）。
#[derive(Clone, Copy)]
pub(crate) enum DownloadVerifier<'a> {
    Sha256(&'a str),
    #[cfg(feature = "desktop")]
    Minisign {
        pubkey_base64: &'a str,
        signature_raw: &'a str,
    },
}

enum ActiveVerifier<'a> {
    Sha256 {
        hasher: Sha256,
        expected: &'a str,
    },
    #[cfg(feature = "desktop")]
    Minisign(Box<minisign_verify::StreamVerifier<'a>>),
}

impl ActiveVerifier<'_> {
    fn update(&mut self, chunk: &[u8]) {
        match self {
            Self::Sha256 { hasher, .. } => hasher.update(chunk),
            #[cfg(feature = "desktop")]
            Self::Minisign(v) => v.update(chunk),
        }
    }

    fn finalize(self) -> Result<(), String> {
        match self {
            Self::Sha256 { hasher, expected } => {
                if hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected.trim()) {
                    Ok(())
                } else {
                    Err("安装包完整性校验失败（SHA-256 不匹配）".into())
                }
            }
            #[cfg(feature = "desktop")]
            Self::Minisign(mut v) => v
                .finalize()
                .map_err(|err| format!("更新包 minisign 签名校验失败: {err}")),
        }
    }
}

/// 单次流式分片下载的安全边界配置。
#[derive(Clone, Copy)]
pub(crate) struct StreamPartSpec {
    pub(crate) expected_size: Option<u64>,
    pub(crate) max_bytes: u64,
    pub(crate) max_duration: Duration,
}

/// 校验下载响应头（HTTP 200、非空、长度与清单匹配且不超安全上限），返回 `(response, 预期总字节数)`。
pub(crate) fn validate_response_head(
    resp: reqwest::Response,
    spec: StreamPartSpec,
) -> Result<(reqwest::Response, u64), String> {
    let status = resp.status();
    if status != reqwest::StatusCode::OK {
        return Err(format!("下载源返回 HTTP {}", status.as_u16()));
    }
    let content_length = resp.content_length();
    if content_length == Some(0) {
        return Err("下载的安装包内容为空".into());
    }
    if let Some(expected) = spec.expected_size
        && let Some(len) = content_length
        && len != expected
    {
        return Err(format!(
            "安装包大小与签名清单不匹配（预期 {expected} 字节，响应 {len} 字节）"
        ));
    }
    let total = spec
        .expected_size
        .unwrap_or_else(|| content_length.unwrap_or(0));
    if total > spec.max_bytes {
        return Err("安装包超出安全大小上限".into());
    }
    Ok((resp, total))
}

/// 从已建立的 HTTP 响应流（含竞速期预读缓冲）完成写盘、实时验签/哈希、低速熔断与 `sync_all` 落盘。
pub(crate) async fn finish_open_download_to_part<F>(
    open: OpenDownload,
    part_path: &Path,
    spec: StreamPartSpec,
    verifier: DownloadVerifier<'_>,
    low_speed: Option<LowSpeedPolicy>,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u64),
{
    if spec.expected_size.is_some_and(|s| s > spec.max_bytes) {
        return Err("安装包超出安全大小上限".into());
    }
    #[cfg(feature = "desktop")]
    let minisign_pair = match verifier {
        DownloadVerifier::Sha256(_) => None,
        DownloadVerifier::Minisign {
            pubkey_base64,
            signature_raw,
        } => Some(crate::verify::decode_minisign_pair(
            pubkey_base64,
            signature_raw,
        )?),
    };
    #[cfg(feature = "desktop")]
    let mut active = match (&verifier, &minisign_pair) {
        (DownloadVerifier::Minisign { .. }, Some((pk, sig))) => ActiveVerifier::Minisign(Box::new(
            pk.verify_stream(sig)
                .map_err(|err| format!("初始化流式验签失败: {err}"))?,
        )),
        (DownloadVerifier::Sha256(expected), _) => ActiveVerifier::Sha256 {
            hasher: Sha256::new(),
            expected,
        },
        (DownloadVerifier::Minisign { .. }, None) => {
            return Err("初始化流式验签失败: 缺少签名对".into());
        }
    };
    #[cfg(not(feature = "desktop"))]
    let mut active = match verifier {
        DownloadVerifier::Sha256(expected) => ActiveVerifier::Sha256 {
            hasher: Sha256::new(),
            expected,
        },
    };

    let max_allowed = spec.expected_size.unwrap_or(spec.max_bytes);
    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = open_opts
        .open(part_path)
        .await
        .map_err(|err| format!("创建临时安装包失败: {err}"))?;

    let mut downloaded: u64 = 0;
    let mut last_percent: u64 = 0;
    let mut speed_watch = low_speed.map(LowSpeedWatch::new);

    if !open.buffered.is_empty() {
        downloaded = open.buffered.len() as u64;
        if downloaded > max_allowed {
            return Err(if let Some(expected) = spec.expected_size {
                format!("安装包大小超出签名清单预期（预期 {expected} 字节）")
            } else {
                "安装包超出安全大小上限".into()
            });
        }
        active.update(&open.buffered);
        file.write_all(&open.buffered)
            .await
            .map_err(|err| format!("写入临时安装包失败: {err}"))?;
        if let Some(pct) = download_progress_pct(downloaded, open.total) {
            let bounded = pct.min(99);
            if bounded > last_percent {
                last_percent = bounded;
                on_progress(bounded);
            }
        }
    }

    if let Some(resp) = open.remaining {
        let mut stream = resp.bytes_stream();
        let deadline = tokio::time::Instant::now() + spec.max_duration;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err("下载耗时超出安全上限".into());
            }
            let max_step = speed_watch.as_ref().map_or(DOWNLOAD_READ_TIMEOUT, |w| {
                DOWNLOAD_READ_TIMEOUT.min(w.stall_timeout())
            });
            let step = (deadline - now).min(max_step);
            let next = tokio::time::timeout(step, stream.next())
                .await
                .map_err(|_| "读取安装包分块超时".to_owned())?;
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(|err| format!("读取安装包数据失败: {err}"))?;
            let chunk_len = chunk.len() as u64;
            downloaded = downloaded.saturating_add(chunk_len);
            if downloaded > max_allowed {
                return Err(if let Some(expected) = spec.expected_size {
                    format!("安装包大小超出签名清单预期（预期 {expected} 字节）")
                } else {
                    "安装包超出安全大小上限".into()
                });
            }
            if let Some(watch) = speed_watch.as_mut() {
                watch.record(chunk_len)?;
            }
            active.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|err| format!("写入临时安装包失败: {err}"))?;
            // 流式阶段进度上限锁在 99%，留待验签与原子落盘完成后再上报 100%。
            if let Some(pct) = download_progress_pct(downloaded, open.total) {
                let bounded = pct.min(99);
                if bounded > last_percent {
                    last_percent = bounded;
                    on_progress(bounded);
                }
            }
        }
    }

    if downloaded == 0 {
        return Err("下载的安装包内容为空".into());
    }
    if let Some(expected) = spec.expected_size
        && downloaded != expected
    {
        return Err(format!(
            "安装包下载不完整（预期 {expected} 字节，实际 {downloaded} 字节）"
        ));
    }
    active.finalize()?;
    file.sync_all()
        .await
        .map_err(|err| format!("同步临时安装包失败: {err}"))?;
    Ok(())
}

/// 从单个 HTTP 源流式下载到 `part_path` 并实时完成完整性/签名校验与 `sync_all` 落盘（桌面单测直调辅助）。
#[cfg(all(test, feature = "desktop"))]
pub(crate) async fn stream_download_to_part<F>(
    client: &Client,
    url: &Url,
    part_path: &Path,
    spec: StreamPartSpec,
    verifier: DownloadVerifier<'_>,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u64),
{
    stream_download_to_part_with_policy(client, url, part_path, spec, verifier, None, on_progress)
        .await
}

pub(crate) async fn stream_download_to_part_with_policy<F>(
    client: &Client,
    url: &Url,
    part_path: &Path,
    spec: StreamPartSpec,
    verifier: DownloadVerifier<'_>,
    low_speed: Option<LowSpeedPolicy>,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u64),
{
    if spec.expected_size.is_some_and(|s| s > spec.max_bytes) {
        return Err("安装包超出安全大小上限".into());
    }
    let resp = tokio::time::timeout(DOWNLOAD_READ_TIMEOUT, client.get(url.clone()).send())
        .await
        .map_err(|_| "下载响应头超时".to_owned())?
        .map_err(|err| format!("下载请求失败: {err}"))?;
    let (resp, total) = validate_response_head(resp, spec)?;
    let open = OpenDownload {
        idx: 0,
        total,
        buffered: Vec::new(),
        remaining: Some(resp),
    };
    finish_open_download_to_part(open, part_path, spec, verifier, low_speed, on_progress).await
}

/// 多源流式下载参数。
pub(crate) struct VerifiedDownloadSpec<'a> {
    pub(crate) url: &'a Url,
    pub(crate) winning_prefix: Option<&'a str>,
    pub(crate) user_agent_version: &'a str,
    pub(crate) cfg: &'a UpdaterConfig,
    pub(crate) final_path: &'a Path,
    pub(crate) part: StreamPartSpec,
}

/// 逐源/并行测速流式下载、校验并原子落盘至 `final_path`；任意阶段失败或被取消时自动清理 `.part` 残片。
pub(crate) async fn stream_download_verified<MkPart, F>(
    spec: VerifiedDownloadSpec<'_>,
    verifier: DownloadVerifier<'_>,
    make_part_path: MkPart,
    on_progress: F,
) -> Result<PathBuf, String>
where
    MkPart: FnMut() -> PathBuf,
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
    let opts = RaceDownloadOpts {
        part: spec.part,
        race: RaceConfig::default(),
        low_speed: Some(LowSpeedPolicy::default()),
    };
    stream_download_candidates_verified(
        &candidates,
        spec.final_path,
        opts,
        verifier,
        make_part_path,
        on_progress,
    )
    .await
}
