//! 桌面端与移动端更新共享的受控 HTTPS 客户端、重定向白名单与有界读取工具。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::{Client, Proxy, redirect};
use url::Url;

use crate::mirror::{env_no_proxy, is_github_host};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
pub(crate) const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_REDIRECTS: usize = 5;

pub(crate) fn decide_redirect(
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

pub(crate) fn build_client(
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

pub(crate) fn build_client_with_no_proxy(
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
pub(crate) fn shared_rustls_config() -> Result<rustls::ClientConfig, String> {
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

pub(crate) async fn fetch_bounded(
    client: &Client,
    url: &Url,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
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
