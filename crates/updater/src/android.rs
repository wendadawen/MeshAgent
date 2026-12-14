//! Android 更新清单检查（强制 minisign 验签）与 APK 有界流式下载（SHA-256 校验 + 旧包清理）。

#![deny(clippy::large_futures)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, Proxy, redirect};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::mirror::{
    UpdaterConfig, apply_mirror_prefix, build_check_attempts, build_download_attempts,
    is_allowed_release_asset, is_github_host, system_proxy_url,
};
use crate::verify::{
    AndroidManifest, is_newer_version, is_valid_sha256_hex, parse_semver, verify_minisign,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CHECK_TIMEOUT: Duration = Duration::from_secs(18);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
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

    for (prefix, use_proxy) in attempts {
        let client = match build_client(
            prefix.as_deref(),
            use_proxy.then_some(proxy.as_ref()).flatten(),
            CHECK_TIMEOUT,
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
        let asset_url =
            Url::parse(manifest.url.trim()).map_err(|err| format!("安装包地址无效: {err}"))?;
        if !is_allowed_release_asset(repo, &asset_url) {
            return Err("更新清单中的安装包地址不属于官方发布仓库".into());
        }
        if !is_valid_sha256_hex(&manifest.sha256) {
            return Err("更新清单缺少有效的 SHA-256 校验值".into());
        }
        if !is_newer_version(current_version, &manifest.version)? {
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

    Err(last_error.unwrap_or_else(|| "无法连接到更新服务".into()))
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

    let part_path = dest_dir.join(format!("MeshAgent-{}.apk.part", release.version));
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
            DOWNLOAD_TIMEOUT,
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
            Ok(actual_sha256) if actual_sha256.eq_ignore_ascii_case(&release.sha256) => {
                if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(format!("落盘安装包失败: {err}"));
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

/// 清理未完成的 `.part` 临时文件以及版本号不高于当前已装版本的旧 APK。
pub async fn cleanup_stale_apks(dest_dir: &Path, current_version: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dest_dir).await else {
        return;
    };
    let cur = parse_semver(current_version).ok();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.ends_with(".part") {
            let _ = tokio::fs::remove_file(&path).await;
            continue;
        }
        let ver = name
            .strip_prefix("MeshAgent-")
            .and_then(|rest| rest.strip_suffix(".apk"));
        let stale = match (ver.and_then(|v| parse_semver(v).ok()), &cur) {
            (Some(apk_ver), Some(cur_ver)) => apk_ver.cmp_precedence(cur_ver).is_le(),
            _ => true,
        };
        if stale {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

fn build_client(
    mirror_prefix: Option<&str>,
    proxy_url: Option<&Url>,
    timeout: Duration,
    current_version: &str,
) -> Result<Client, String> {
    let mirror_host = mirror_prefix
        .and_then(|p| Url::parse(p).ok())
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let tls_config = build_rustls_config()?;
    let redirect_policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("更新源重定向次数过多");
        }
        let next = attempt.url();
        let host_ok = next.host_str().is_some_and(|h| {
            is_github_host(h)
                || mirror_host
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case(h))
        });
        if next.scheme() != "https" || !host_ok {
            return attempt.error("拒绝不受信任的更新重定向目标");
        }
        attempt.follow()
    });
    let mut builder = Client::builder()
        .use_preconfigured_tls(tls_config)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .user_agent(format!("MeshAgent-Updater/{current_version}"))
        .redirect(redirect_policy);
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
) -> Result<String, String>
where
    F: FnMut(u64),
{
    let resp = client
        .get(url.clone())
        .send()
        .await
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
    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|err| format!("创建临时安装包失败: {err}"))?;
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_percent: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| format!("读取安装包数据失败: {err}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_APK_BYTES {
            return Err("安装包超出安全大小上限".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|err| format!("写入临时安装包失败: {err}"))?;
        if let Some(pct) = downloaded
            .saturating_mul(100)
            .checked_div(total)
            .map(|v| v.min(100))
            && pct != last_percent
        {
            last_percent = pct;
            on_progress(pct);
        }
    }
    file.flush()
        .await
        .map_err(|err| format!("刷新临时安装包失败: {err}"))?;
    Ok(hex::encode(hasher.finalize()))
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
mod tests {
    use super::*;

    #[tokio::test]
    async fn cleanup_compares_apks_without_build_metadata() {
        let dir = std::env::temp_dir().join(format!("mesh-updater-stale-{}", std::process::id()));
        let same = dir.join("MeshAgent-1.2.3+build.2.apk");
        let newer = dir.join("MeshAgent-1.2.4-rc.1+build.1.apk");
        tokio::fs::create_dir(&dir).await.expect("创建测试目录");
        tokio::fs::write(&same, b"same")
            .await
            .expect("写入同版本安装包");
        tokio::fs::write(&newer, b"newer")
            .await
            .expect("写入新版本安装包");
        cleanup_stale_apks(&dir, "1.2.3+build.1").await;
        assert!(!same.exists(), "仅构建号更高的同版本安装包应清理");
        assert!(newer.exists(), "更高版本的预发布包应保留");
        tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
    }

    #[tokio::test]
    async fn failed_rename_removes_verified_part() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("mesh-updater-rename-{}", std::process::id()));
        let target = dir.join("MeshAgent-1.2.4.apk");
        // 用目录占住最终路径，稳定触发文件重命名失败，不依赖当前用户的权限。
        tokio::fs::create_dir_all(&target)
            .await
            .expect("占用目标路径");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
        let addr = listener.local_addr().expect("监听地址");
        let release = VerifiedAndroidRelease {
            version: "1.2.4".into(),
            url: Url::parse(&format!("http://{addr}/1.2.4.apk")).expect("测试地址"),
            sha256: hex::encode(Sha256::digest(b"apk")),
            size: 3,
            notes: None,
            winning_prefix: None,
        };
        let serve = async {
            let (mut socket, _) = listener.accept().await.expect("本地下载请求");
            let mut lines = BufReader::new(&mut socket).lines();
            while let Some(line) = lines.next_line().await.expect("读取请求") {
                if line.is_empty() {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\napk")
                .await
                .expect("返回安装包");
        };
        let cfg = UpdaterConfig::default();
        let download = download_verified_apk(&release, "1.2.3", &cfg, &dir, |_| {});
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, download)
        })
        .await
        .expect("本机下载超时");
        assert!(result.expect_err("应落盘失败").contains("落盘安装包失败"));
        assert!(target.is_dir(), "不能误删原目标");
        assert!(
            !dir.join("MeshAgent-1.2.4.apk.part").exists(),
            "不能残留临时安装包"
        );
        tokio::fs::remove_dir_all(dir).await.expect("清理测试目录");
    }

    #[tokio::test]
    async fn apk_download_future_reuses_verified_cache_with_bounded_size() {
        let data = vec![0x5a; 128 * 1024 + 1];
        let release = VerifiedAndroidRelease {
            version: "1.1.0".into(),
            // 缓存未命中时直接请求失败，保证单测不会访问外部网络。
            url: Url::parse("file:///MeshAgent-1.1.0.apk").unwrap(),
            sha256: hex::encode(Sha256::digest(&data)),
            size: data.len() as u64,
            notes: None,
            winning_prefix: None,
        };
        let dest_dir =
            std::env::temp_dir().join(format!("mesh-updater-cache-{}", std::process::id()));
        let path = dest_dir.join("MeshAgent-1.1.0.apk");
        let cfg = UpdaterConfig::default();
        let mut progress = Vec::new();
        let download =
            download_verified_apk(&release, "1.0.0", &cfg, &dest_dir, |pct| progress.push(pct));
        let size = std::mem::size_of_val(&download);
        // 限制传递到 Android IPC 命令的 Future 体积，避免大缓冲区随异步状态机一起复制到线程栈。
        assert!(size <= 16 * 1024, "APK 下载 Future 过大：{size} 字节");

        tokio::fs::create_dir(&dest_dir).await.unwrap();
        tokio::fs::write(&path, &data).await.unwrap();
        let reused = download.await;
        let wrong_hash = verify_existing_file_sha256(&path, &"0".repeat(64)).await;
        tokio::fs::remove_dir_all(&dest_dir).await.unwrap();

        assert_eq!(reused.unwrap(), path);
        assert_eq!(progress, [100]);
        assert!(!wrong_hash);
    }
}
