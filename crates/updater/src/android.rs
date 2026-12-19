//! Android 更新清单检查（强制 minisign 验签）与 APK 有界流式下载（SHA-256 校验 + 旧包清理）。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, Proxy, redirect};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::mirror::{
    UpdaterConfig, apply_mirror_prefix, build_check_attempts, build_download_attempts,
    has_unsafe_path_str, is_allowed_release_asset, is_github_host,
    should_probe_next_after_non_newer, system_proxy_url,
};
use crate::util::download_progress_pct;
use crate::verify::{
    AndroidManifest, is_newer_version, is_valid_sha256_hex, parse_semver, verify_minisign,
};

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

/// 检查 Android 是否有新版本：同步拉取 `android-latest.json` 与 `.sig` 并完成 minisign 验签。
pub async fn check_android_update(
    repo: &str,
    pubkey_base64: &str,
    current_version: &str,
    cfg: &UpdaterConfig,
) -> Result<Option<VerifiedAndroidRelease>, String> {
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
    let mut last_error: Option<String> = None;
    let mut saw_up_to_date = false;

    for (prefix, use_proxy) in attempts {
        let client = match build_client(
            prefix.as_deref(),
            use_proxy.then_some(proxy.as_ref()).flatten(),
            Some(CHECK_TIMEOUT),
            current_version,
        ) {
            Ok(c) => c,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        let manifest_url = apply_mirror_prefix(prefix.as_deref(), &manifest_origin);
        let sig_url = apply_mirror_prefix(prefix.as_deref(), &sig_origin);

        let manifest_bytes = match fetch_bounded(&client, &manifest_url, MAX_MANIFEST_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(prefix = ?prefix, error = %err, "拉取 Android 更新清单失败");
                last_error = Some(err);
                continue;
            }
        };
        let sig_bytes = match fetch_bounded(&client, &sig_url, MAX_SIG_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(prefix = ?prefix, error = %err, "拉取 Android 更新签名失败");
                last_error = Some(err);
                continue;
            }
        };
        let Ok(sig_text) = String::from_utf8(sig_bytes) else {
            let err = "更新签名文件不是有效 UTF-8 文本".to_owned();
            tracing::warn!(prefix = ?prefix, error = %err, "更新源签名解码失败，切换下一个源");
            last_error = Some(err);
            continue;
        };
        if let Err(err) = verify_minisign(pubkey_base64, &manifest_bytes, &sig_text) {
            tracing::warn!(prefix = ?prefix, error = %err, "更新源签名校验失败，拒绝该源并切换下一个");
            last_error = Some(err);
            continue;
        }
        let manifest: AndroidManifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|err| format!("解析更新清单 JSON 失败: {err}"))?;
        let raw_asset_url = manifest.url.trim();
        if has_unsafe_path_str(raw_asset_url) {
            return Err("更新清单中的安装包地址包含非法路径转义".into());
        }
        let asset_url =
            Url::parse(raw_asset_url).map_err(|err| format!("安装包地址无效: {err}"))?;
        if !is_allowed_release_asset(repo, &asset_url) {
            return Err("更新清单中的安装包地址不属于官方发布仓库".into());
        }
        if !is_valid_sha256_hex(&manifest.sha256) {
            return Err("更新清单缺少有效的 SHA-256 校验值".into());
        }
        if !is_newer_version(current_version, &manifest.version)? {
            if should_probe_next_after_non_newer(prefix.as_deref()) {
                tracing::debug!(
                    prefix = ?prefix,
                    version = %manifest.version,
                    "第三方镜像返回非更新版本，继续探测后续源防止陈旧缓存冻结更新"
                );
                saw_up_to_date = true;
                continue;
            }
            return Ok(None);
        }
        let notes = manifest
            .notes
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        return Ok(Some(VerifiedAndroidRelease {
            version: manifest.version.trim().to_owned(),
            url: asset_url,
            sha256: manifest.sha256.trim().to_ascii_lowercase(),
            size: manifest.size,
            notes,
            winning_prefix: prefix,
        }));
    }

    if saw_up_to_date {
        return Ok(None);
    }
    Err(last_error.unwrap_or_else(|| "无法连接到更新服务".into()))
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
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64),
{
    static PART_SEQ: AtomicU64 = AtomicU64::new(1);
    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|err| format!("创建更新缓存目录失败: {err}"))?;
    cleanup_stale_apks(dest_dir, current_version).await;

    let final_path = dest_dir.join(format!("MeshAgent-{}.apk", release.version));
    if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
        if verify_existing_file_sha256(&final_path, &release.sha256).await {
            on_progress(100);
            return Ok(final_path);
        }
        let _ = tokio::fs::remove_file(&final_path).await;
    }

    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let part_path = dest_dir.join(format!(
        "MeshAgent-{}.{}.{seq}.apk.part",
        release.version,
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
    for (url, prefix, use_proxy) in attempts {
        let _ = tokio::fs::remove_file(&part_path).await;
        on_progress(0);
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
        match stream_download_and_hash(&client, &url, &part_path, release.size, &mut on_progress)
            .await
        {
            Ok((actual_sha256, last_percent))
                if actual_sha256.eq_ignore_ascii_case(&release.sha256) =>
            {
                if last_percent < 100 {
                    on_progress(100);
                }
                if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(format!("落盘安装包失败: {err}"));
                }
                part_guard.disarm();
                #[cfg(unix)]
                {
                    let dir = dest_dir.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(d) = std::fs::File::open(dir) {
                            let _ = d.sync_all();
                        }
                    })
                    .await;
                }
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

/// 清理其他进程残留/旧版固定名的 `.part` 临时文件以及版本号不高于当前已装版本的旧 APK。
/// 保留当前进程正在写入的唯一 `.{pid}.{seq}.apk.part` 文件，避免并发下载互删。
pub async fn cleanup_stale_apks(dest_dir: &Path, current_version: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let cur = parse_semver(current_version).ok();
    let my_pid = std::process::id().to_string();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".part") {
            if is_stale_part_file(&name, &my_pid) {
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

/// 判定 `.part` 临时包是否属于陈旧残留：形如 `MeshAgent-{ver}.{pid}.{seq}.apk.part` 且 PID 等于本进程时保留。
fn is_stale_part_file(name: &str, my_pid: &str) -> bool {
    let Some(stem) = name.strip_suffix(".apk.part") else {
        return true;
    };
    let mut parts = stem.rsplitn(3, '.');
    let Some(seq) = parts.next() else {
        return true;
    };
    let Some(pid) = parts.next() else {
        return true;
    };
    let Some(prefix) = parts.next() else {
        return true;
    };
    let looks_unique = prefix.starts_with("MeshAgent-")
        && !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit());
    !(looks_unique && pid == my_pid)
}

fn decide_redirect(
    mirror_host: Option<&str>,
    next: &Url,
    prev_len: usize,
) -> Result<(), &'static str> {
    if prev_len >= MAX_REDIRECTS {
        return Err("更新源重定向次数过多");
    }
    if next.scheme() != "https" {
        return Err("拒绝不受信任的更新重定向目标");
    }
    let Some(host) = next.host_str() else {
        return Err("拒绝不受信任的更新重定向目标");
    };
    if let Some(mirror) = mirror_host {
        // 镜像客户端关闭了系统代理：遇到 302 回落 GitHub 主机时立即失败切换下一源，避免直连卡满超时。
        if mirror.eq_ignore_ascii_case(host) {
            return Ok(());
        }
        if is_github_host(host) {
            return Err("镜像源重定向至非镜像 GitHub 主机，快速切换下一源");
        }
        return Err("拒绝不受信任的更新重定向目标");
    }
    if !is_github_host(host) {
        return Err("拒绝不受信任的更新重定向目标");
    }
    Ok(())
}

fn build_client(
    mirror_prefix: Option<&str>,
    proxy_url: Option<&Url>,
    total_timeout: Option<Duration>,
    current_version: &str,
) -> Result<Client, String> {
    let mirror_host = mirror_prefix
        .and_then(|p| Url::parse(p).ok())
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let tls_config = build_rustls_config()?;
    let redirect_policy = redirect::Policy::custom(move |attempt| {
        match decide_redirect(
            mirror_host.as_deref(),
            attempt.url(),
            attempt.previous().len(),
        ) {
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
        let p = Proxy::all(proxy.as_str()).map_err(|err| format!("代理配置无效: {err}"))?;
        builder = builder.proxy(p);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|err| format!("构造更新 HTTP 客户端失败: {err}"))
}

fn build_rustls_config() -> Result<rustls::ClientConfig, String> {
    // 使用纯 Rust/汇编的 ring 加密后端，避免 Android NDK 交叉编译依赖 CMake/aws-lc-rs。
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("初始化 TLS 协议失败: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth())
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
) -> Result<(String, u64), String>
where
    F: FnMut(u64),
{
    let resp = tokio::time::timeout(DOWNLOAD_READ_TIMEOUT, client.get(url.clone()).send())
        .await
        .map_err(|_| "下载响应头超时".to_owned())?
        .map_err(|err| format!("下载请求失败: {err}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("下载源返回 HTTP {}", status.as_u16()));
    }
    let total = resp
        .content_length()
        .filter(|&n| n > 0)
        .unwrap_or(expected_size);
    if total > MAX_APK_BYTES {
        return Err("安装包超出安全大小上限".into());
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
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
        if downloaded > MAX_APK_BYTES {
            return Err("安装包超出安全大小上限".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("写入临时安装包失败: {err}"))?;
        if let Some(pct) = download_progress_pct(downloaded, total)
            && pct != last_percent
        {
            last_percent = pct;
            on_progress(pct);
        }
    }
    file.sync_all()
        .await
        .map_err(|err| format!("同步临时安装包失败: {err}"))?;
    Ok((hex::encode(hasher.finalize()), last_percent))
}

async fn verify_existing_file_sha256(path: &Path, expected_hex: &str) -> bool {
    use tokio::io::AsyncReadExt;
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut hasher = Sha256::new();
    // 缓冲区放在堆上，避免整个 64 KiB 数组被内嵌到下载 Future 并随 Android IPC 调用在栈上复制。
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual = hex::encode(hasher.finalize());
    actual.eq_ignore_ascii_case(expected_hex)
}

#[cfg(test)]
#[path = "android_tests.rs"]
mod tests;
