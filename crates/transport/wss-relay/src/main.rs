//! MeshAgent WSS 盲转中继可执行入口。

use std::env;
use std::net::IpAddr;

use mesh_transport::shared::unmap_ipv4;
use mesh_wss_relay::{ClientIpHeader, RelayConfig, serve_with_shutdown};
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const MIN_RELAY_TOKEN_LEN: usize = 24;

/// 严格解析逗号分隔的 `RELAY_TRUSTED_PROXIES`，统一做 IPv4-mapped IPv6 归一化；含空项或非法 IP 直接报错。
fn parse_trusted_proxies(raw: &str) -> Result<Vec<IpAddr>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut proxies = Vec::new();
    for part in raw.split(',') {
        let item = part.trim();
        if item.is_empty() {
            return Err("RELAY_TRUSTED_PROXIES 包含空项，请检查多余逗号".to_owned());
        }
        let ip = item
            .parse::<IpAddr>()
            .map(unmap_ipv4)
            .map_err(|_| format!("RELAY_TRUSTED_PROXIES 包含非法 IP 地址: {item}"))?;
        if !proxies.contains(&ip) {
            proxies.push(ip);
        }
    }
    Ok(proxies)
}

/// 同时监听 `SIGINT`（Ctrl-C）与 Unix `SIGTERM`（systemd / Docker 停止信号），保证优雅退出。
async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                biased;
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    // 默认仅绑定本机回环，强制经本机 HTTPS 反代（Nginx / Caddy）暴露至公网，避免明文裸奔。
    let addr = env::var("RELAY_ADDR").unwrap_or_else(|_| "127.0.0.1:39780".to_string());
    let token = env::var("RELAY_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let trusted_proxies = match env::var("RELAY_TRUSTED_PROXIES") {
        Ok(raw) => match parse_trusted_proxies(&raw) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("拒绝启动：{err}");
                std::process::exit(1);
            }
        },
        Err(_) => Vec::new(),
    };
    let client_ip_header = match env::var("RELAY_CLIENT_IP_HEADER") {
        Ok(raw) => match ClientIpHeader::parse(&raw) {
            Ok(mode) => mode,
            Err(err) => {
                eprintln!("拒绝启动：{err}");
                std::process::exit(1);
            }
        },
        Err(_) => ClientIpHeader::default(),
    };
    let allow_anonymous = matches!(
        env::var("RELAY_ALLOW_ANONYMOUS").as_deref(),
        Ok("1" | "true" | "TRUE")
    );
    if token.is_none() && !allow_anonymous {
        eprintln!(
            "拒绝以无认证模式启动：请设置 RELAY_TOKEN（如确需本地匿名调试，请显式设置 RELAY_ALLOW_ANONYMOUS=1）"
        );
        std::process::exit(1);
    }
    if let Some(ref secret) = token
        && !allow_anonymous
        && secret.len() < MIN_RELAY_TOKEN_LEN
    {
        eprintln!(
            "拒绝启动：RELAY_TOKEN 长度不足（当前 {} 字节，要求至少 {MIN_RELAY_TOKEN_LEN} 字节高熵随机口令）",
            secret.len()
        );
        std::process::exit(1);
    }

    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("绑定监听地址 {addr} 失败: {err}");
            std::process::exit(1);
        }
    };

    if token.is_none() {
        warn!("WSS 中继正以匿名模式运行（RELAY_ALLOW_ANONYMOUS=1），切勿暴露至公网");
    }
    if !trusted_proxies.is_empty() && client_ip_header == ClientIpHeader::Peer {
        warn!(
            "已配置 RELAY_TRUSTED_PROXIES 但未显式指定 RELAY_CLIENT_IP_HEADER，当前保守按 peer_ip 限频"
        );
    }
    info!(
        addr = %addr,
        auth = token.is_some(),
        trusted_proxies = trusted_proxies.len(),
        client_ip_header = ?client_ip_header,
        "MeshAgent WSS 中继已启动"
    );

    if let Err(err) = serve_with_shutdown(
        listener,
        RelayConfig {
            token,
            trusted_proxies,
        },
        client_ip_header,
        async {
            wait_shutdown_signal().await;
            info!("收到退出信号，正在停止接入并通知活跃连接优雅关闭");
        },
    )
    .await
    {
        eprintln!("中继服务异常退出: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn parse_trusted_proxies_normalizes_valid_ips_and_rejects_invalid_entries() {
        assert!(parse_trusted_proxies("").expect("empty").is_empty());
        assert!(parse_trusted_proxies("   ").expect("spaces").is_empty());

        let parsed =
            parse_trusted_proxies("10.0.0.1, ::ffff:10.0.0.2, 10.0.0.1").expect("valid proxies");
        assert_eq!(
            parsed,
            vec![
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            ]
        );

        for bad in [
            "10.0.0.1,not-an-ip",
            "10.0.0.1,",
            ",10.0.0.1",
            "10.0.0.1,,10.0.0.2",
        ] {
            assert!(
                parse_trusted_proxies(bad).is_err(),
                "必须拒绝非法代理配置: {bad}"
            );
        }
    }
}
