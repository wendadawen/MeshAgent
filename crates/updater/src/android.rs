//! Android 更新清单检查（强制 minisign 验签）与 APK 有界流式下载（SHA-256 校验 + 旧包清理）。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use reqwest::{Client, Proxy, redirect};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::mirror::{
    ProbeOutcome, UpdaterConfig, apply_mirror_prefix, build_check_attempts,
    build_download_attempts, env_no_proxy, is_allowed_any_repo_release_asset, is_github_host,
    probe_check_attempts, system_proxy_url,
};
use crate::util::{
    RegularFileError, STALE_TMP_MAX_AGE, download_progress_pct, is_metadata_stale,
    is_newer_version, open_regular_single_link, parse_semver, strip_v_prefix, sync_parent_dir,
};
use crate::verify::{is_valid_sha256_hex, verify_android_manifest, verify_file_sha256};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_MAX_DURATION: Duration = Duration::from_secs(900);
const MAX_REDIRECTS: usize = 5;
const MAX_MANIFEST_BYTES: usize = 128 * 1024;
const MAX_SIG_BYTES: usize = 16 * 1024;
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

struct AndroidCheckContext<'a> {
    repo: &'a str,
    pubkey_base64: &'a str,
    current_version: &'a str,
    manifest_origin: &'a Url,
    sig_origin: &'a Url,
    proxy: Option<&'a Url>,
}

/// 检查 Android 是否有新版本：同步拉取 `android-latest.json` 与 `.sig` 并完成 minisign 验签。
pub async fn check_android_update(
    repo: &str,
    pubkey_base64: &str,
    current_version: &str,
    cfg: &UpdaterConfig,
) -> Result<ProbeOutcome<VerifiedAndroidRelease>, String> {
    parse_semver(current_version)?;
    let manifest_origin = Url::parse(&format!(
        "https://github.com/{repo}/releases/latest/download/android-latest.json"
    ))
    .map_err(|err| format!("构造更新清单地址失败: {err}"))?;
    let sig_origin = Url::parse(&format!(
        "https://github.com/{repo}/releases/latest/download/android-latest.json.sig"
    ))
    .map_err(|err| format!("构造更新签名地址失败: {err}"))?;

    let proxy = system_proxy_url();
    let attempts = build_check_attempts(cfg, proxy.is_some());
    let ctx = AndroidCheckContext {
        repo,
        pubkey_base64,
        current_version,
        manifest_origin: &manifest_origin,
        sig_origin: &sig_origin,
        proxy: proxy.as_ref(),
    };
    let ctx_ref = &ctx;

    probe_check_attempts(attempts, |prefix, use_proxy| async move {
        try_check_android_source(ctx_ref, prefix.as_deref(), use_proxy).await
    })
    .await
}

async fn try_check_android_source(
    ctx: &AndroidCheckContext<'_>,
    prefix: Option<&str>,
    use_proxy: bool,
) -> Result<Option<VerifiedAndroidRelease>, String> {
    let client = build_client(
        prefix,
        use_proxy.then_some(ctx.proxy).flatten(),
        Some(CHECK_TIMEOUT),
        ctx.current_version,
    )?;
    let manifest_url = apply_mirror_prefix(prefix, ctx.manifest_origin);
    let sig_url = apply_mirror_prefix(prefix, ctx.sig_origin);

    let manifest_bytes = fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES).await?;
    let sig_bytes = fetch_bounded(&client, &sig_url, MAX_SIG_BYTES).await?;
    verify_android_manifest(
        ctx.repo,
        ctx.pubkey_base64,
        ctx.current_version,
        &manifest_bytes,
        sig_bytes,
        prefix,
    )
}

/// 临时 `.apk.part` RAII 清理守卫：下载 Future 被取消或异常退出时自动删除残片，避免滞留至进程重启。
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
            let _ = std::fs::remove_file(&self.path);
        }
    }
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
    if !is_allowed_any_repo_release_asset(&release.url) {
        return Err("安装包下载地址必须是受信任的 GitHub 官方 HTTPS 发布资产地址".into());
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
    let mut part_guard = PartFileGuard::new(part_path.clone());
    let proxy = system_proxy_url();
    let attempts = build_download_attempts(
        release.winning_prefix.as_deref(),
        cfg,
        proxy.is_some(),
        &release.url,
    );

    let mut last_error: Option<String> = None;
    let mut last_emitted_pct: Option<u64> = None;
    let mut emit_progress = |pct: u64| {
        if last_emitted_pct != Some(pct) {
            last_emitted_pct = Some(pct);
            on_progress(pct);
        }
    };

    for (url, prefix, use_proxy) in attempts {
        let _ = tokio::fs::remove_file(&part_path).await;
        let client = match build_client(
            prefix.as_deref(),
            use_proxy.then_some(proxy.as_ref()).flatten(),
            None,
            current_version,
        ) {
            Ok(c) => c,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        emit_progress(0);
        match stream_download_and_hash(&client, &url, &part_path, release.size, &mut emit_progress)
            .await
        {
            Ok(actual_sha256) if actual_sha256.eq_ignore_ascii_case(expected_sha256) => {
                if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(format!("落盘安装包失败: {err}"));
                }
                part_guard.disarm();
                sync_parent_dir(&final_path).await;
                // 仅在 SHA-256 校验通过且原子落盘完成后再上报 100%，避免坏包或落盘失败前误闪完成态。
                emit_progress(100);
                return Ok(final_path);
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!(url = %url, "下载的 APK SHA-256 校验不匹配，切换下一个更新源");
                last_error = Some("安装包完整性校验失败（SHA-256 不匹配）".into());
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                tracing::warn!(url = %url, error = %err, "APK 下载尝试失败，切换下一个地址");
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| "下载安装包失败".into()))
}

/// 清理超期未完成的 `.part` 临时文件以及版本号不高于当前已装版本的旧 APK。
/// 保留当前进程正在写入的唯一 `.{pid}.{seq}.apk.part` 以及尚未超过宽限期的他进程在途分片，避免并发下载互删。
pub async fn cleanup_stale_apks(dest_dir: &Path, current_version: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let cur = parse_semver(current_version).ok();
    let my_pid = std::process::id().to_string();
    let now = SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".part") {
            let is_stale = is_stale_part_file(&name, &my_pid)
                && entry
                    .metadata()
                    .await
                    .ok()
                    .is_some_and(|meta| is_metadata_stale(&meta, now, STALE_TMP_MAX_AGE));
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

/// 判定 `.part` 临时包是否属于陈旧残留：仅匹配 `MeshAgent-*.apk.part`，保留本进程在途唯一命名分片，绝不误删无关 `.part` 文件。
fn is_stale_part_file(name: &str, my_pid: &str) -> bool {
    let Some(stem) = name
        .strip_prefix("MeshAgent-")
        .and_then(|rest| rest.strip_suffix(".apk.part"))
    else {
        return false;
    };
    let mut parts = stem.rsplitn(3, '.');
    let (Some(seq), Some(pid), Some(ver)) = (parts.next(), parts.next(), parts.next()) else {
        return true;
    };
    let is_my_active = parse_semver(ver).is_ok()
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && pid == my_pid;
    !is_my_active
}

fn decide_redirect(
    mirror_authority: Option<(&str, Option<u16>)>,
    next: &Url,
    prev_len: usize,
) -> Result<(), &'static str> {
    if prev_len >= MAX_REDIRECTS {
        return Err("更新源重定向次数过多");
    }
    if next.scheme() != "https" || !next.username().is_empty() || next.password().is_some() {
        return Err("拒绝不受信任的更新重定向目标");
    }
    let Some(host) = next.host_str() else {
        return Err("拒绝不受信任的更新重定向目标");
    };
    if let Some((mirror_host, mirror_port)) = mirror_authority {
        // 镜像客户端关闭了系统代理：仅放行同主机且同端口的镜像重定向，遇到 302 回落 GitHub 时立即切源。
        if mirror_host.eq_ignore_ascii_case(host) && next.port_or_known_default() == mirror_port {
            return Ok(());
        }
        if is_github_host(host) {
            return Err("镜像源重定向至非镜像 GitHub 主机，快速切换下一源");
        }
        return Err("拒绝不受信任的更新重定向目标");
    }
    if next.port().is_some() || !is_github_host(host) {
        return Err("拒绝不受信任的更新重定向目标");
    }
    Ok(())
}

fn build_proxy(proxy_url: &Url, no_proxy_raw: Option<&str>) -> Result<Proxy, String> {
    let proxy = Proxy::all(proxy_url.as_str()).map_err(|err| format!("代理配置无效: {err}"))?;
    let no_proxy = no_proxy_raw.and_then(reqwest::NoProxy::from_string);
    Ok(proxy.no_proxy(no_proxy))
}

fn build_client(
    mirror_prefix: Option<&str>,
    proxy_url: Option<&Url>,
    total_timeout: Option<Duration>,
    current_version: &str,
) -> Result<Client, String> {
    build_client_with_no_proxy(
        mirror_prefix,
        proxy_url,
        env_no_proxy().as_deref(),
        total_timeout,
        current_version,
    )
}

fn build_client_with_no_proxy(
    mirror_prefix: Option<&str>,
    proxy_url: Option<&Url>,
    no_proxy_raw: Option<&str>,
    total_timeout: Option<Duration>,
    current_version: &str,
) -> Result<Client, String> {
    let mirror_authority = mirror_prefix
        .and_then(|p| Url::parse(p).ok())
        .and_then(|u| {
            Some((
                u.host_str()?.to_ascii_lowercase(),
                u.port_or_known_default(),
            ))
        });
    let tls_config = shared_rustls_config()?;
    let redirect_policy = redirect::Policy::custom(move |attempt| {
        let mirror_ref = mirror_authority.as_ref().map(|(h, p)| (h.as_str(), *p));
        match decide_redirect(mirror_ref, attempt.url(), attempt.previous().len()) {
            Ok(()) => attempt.follow(),
            Err(msg) => attempt.error(msg),
        }
    });
    let mut builder = Client::builder()
        .use_preconfigured_tls(tls_config)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(DOWNLOAD_READ_TIMEOUT)
        .user_agent(format!("MeshAgent-Updater/{current_version}"))
        .redirect(redirect_policy);
    if let Some(timeout) = total_timeout {
        builder = builder.timeout(timeout);
    }
    if let Some(proxy) = proxy_url {
        builder = builder.proxy(build_proxy(proxy, no_proxy_raw)?);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|err| format!("构造更新 HTTP 客户端失败: {err}"))
}

/// 进程级缓存共享 `rustls::ClientConfig`（含 `webpki-roots` 根证书库与 `ring` 后端），避免每次探测/下载重复构造。
fn shared_rustls_config() -> Result<rustls::ClientConfig, String> {
    static SHARED_TLS: OnceLock<Result<rustls::ClientConfig, String>> = OnceLock::new();
    SHARED_TLS
        .get_or_init(|| {
            // 使用纯 Rust/汇编的 ring 加密后端，避免 Android NDK 交叉编译依赖 CMake/aws-lc-rs。
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Ok(rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| format!("初始化 TLS 协议失败: {err}"))?
                .with_root_certificates(roots)
                .with_no_client_auth())
        })
        .clone()
}

async fn fetch_bounded(client: &Client, url: &Url, max_bytes: usize) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|err| format!("请求失败: {err}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("更新源返回 HTTP {}", status.as_u16()));
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err("更新响应超出安全大小上限".into());
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| format!("读取响应流失败: {err}"))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err("更新响应超出安全大小上限".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn stream_download_and_hash<F>(
    client: &Client,
    url: &Url,
    part_path: &Path,
    expected_size: u64,
    on_progress: &mut F,
) -> Result<String, String>
where
    F: FnMut(u64),
{
    if expected_size > MAX_APK_BYTES {
        return Err("安装包超出安全大小上限".into());
    }
    let resp = tokio::time::timeout(DOWNLOAD_READ_TIMEOUT, client.get(url.clone()).send())
        .await
        .map_err(|_| "下载响应头超时".to_owned())?
        .map_err(|err| format!("下载请求失败: {err}"))?;
    let status = resp.status();
    if status != reqwest::StatusCode::OK {
        return Err(format!("下载源返回 HTTP {}", status.as_u16()));
    }
    let content_length = resp.content_length();
    if content_length == Some(0) {
        return Err("下载的安装包内容为空".into());
    }
    if expected_size > 0
        && let Some(len) = content_length
        && len != expected_size
    {
        return Err(format!(
            "安装包大小与签名清单不匹配（预期 {expected_size} 字节，响应 {len} 字节）"
        ));
    }
    let total = if expected_size > 0 {
        expected_size
    } else {
        content_length.unwrap_or(0)
    };
    if total > MAX_APK_BYTES {
        return Err("安装包超出安全大小上限".into());
    }
    let max_allowed = if expected_size > 0 {
        expected_size
    } else {
        MAX_APK_BYTES
    };
    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = open_opts
        .open(part_path)
        .await
        .map_err(|err| format!("创建临时安装包失败: {err}"))?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_percent: u64 = 0;
    let deadline = tokio::time::Instant::now() + DOWNLOAD_MAX_DURATION;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err("下载耗时超出安全上限".into());
        }
        let step = (deadline - now).min(DOWNLOAD_READ_TIMEOUT);
        let next = tokio::time::timeout(step, stream.next())
            .await
            .map_err(|_| "读取安装包分块超时".to_owned())?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("读取安装包数据失败: {err}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > max_allowed {
            return Err(if expected_size > 0 {
                format!("安装包大小超出签名清单预期（预期 {expected_size} 字节）")
            } else {
                "安装包超出安全大小上限".into()
            });
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("写入临时安装包失败: {err}"))?;
        // 流式下载阶段上限锁在 99%，留待 SHA-256 校验与原子落盘后再推 100%。
        if let Some(pct) = download_progress_pct(downloaded, total) {
            let bounded = pct.min(99);
            if bounded > last_percent {
                last_percent = bounded;
                on_progress(bounded);
            }
        }
    }
    if downloaded == 0 {
        return Err("下载的安装包内容为空".into());
    }
    if expected_size > 0 && downloaded != expected_size {
        return Err(format!(
            "安装包下载不完整（预期 {expected_size} 字节，实际 {downloaded} 字节）"
        ));
    }
    file.sync_all()
        .await
        .map_err(|err| format!("同步临时安装包失败: {err}"))?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
#[path = "android_tests.rs"]
mod tests;
