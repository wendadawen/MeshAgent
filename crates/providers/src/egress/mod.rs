//! 出口防护解析器（实现 `EgressResolver`）：
//! 负责启动前出口国家探测、防国内直连强校验，以及本机 fail-closed 代理桥缓存复用。

mod bridge;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::traits::{EgressPolicy, EgressResolver, ProviderError, ResolvedProxy};

use bridge::{LoopbackBridge, ProxySpec, probe_exit_country};

const DEFAULT_PROBE_HOST: &str = "www.cloudflare.com";
const DEFAULT_PROBE_PORT: u16 = 80;
const DEFAULT_PROBE_PATH: &str = "/cdn-cgi/trace";

/// 代理出口探测目标（生产默认 Cloudflare Trace，测试可指向本地回环桩）。
#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Default for ProbeTarget {
    fn default() -> Self {
        Self {
            host: DEFAULT_PROBE_HOST.to_owned(),
            port: DEFAULT_PROBE_PORT,
            path: DEFAULT_PROBE_PATH.to_owned(),
        }
    }
}

/// 本地出口防护与代理桥管理器（Hub 全局共享一份，按上游代理 URL 复用本地回环桥）。
pub struct LocalEgressResolver {
    probe: ProbeTarget,
    bridges: Mutex<HashMap<String, Arc<LoopbackBridge>>>,
}

impl Default for LocalEgressResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalEgressResolver {
    pub fn new() -> Self {
        Self::with_probe(ProbeTarget::default())
    }

    pub fn with_probe(probe: ProbeTarget) -> Self {
        Self {
            probe,
            bridges: Mutex::new(HashMap::new()),
        }
    }

    async fn get_or_start_bridge(
        &self,
        key: &str,
        spec: &ProxySpec,
    ) -> Result<String, ProviderError> {
        let mut bridges = self.bridges.lock().await;
        if let Some(existing) = bridges.get(key) {
            return Ok(existing.local_url.clone());
        }
        let started = Arc::new(LoopbackBridge::start(spec.clone()).await?);
        let url = started.local_url.clone();
        bridges.insert(key.to_owned(), started);
        Ok(url)
    }
}

#[async_trait]
impl EgressResolver for LocalEgressResolver {
    async fn resolve(
        &self,
        proxy_url: Option<&str>,
        policy: EgressPolicy,
    ) -> Result<ResolvedProxy, ProviderError> {
        let raw = proxy_url.map(str::trim).filter(|s| !s.is_empty());
        let Some(raw_url) = raw else {
            return match policy {
                EgressPolicy::AllowDirect => Ok(ResolvedProxy {
                    local_http_url: None,
                    exit_country: None,
                    latency_ms: None,
                }),
                EgressPolicy::ProxyOnly => Err(ProviderError::EgressBlocked(
                    "该账号已开启「防国内直连」，但尚未绑定出口代理".into(),
                )),
                EgressPolicy::ProxyWarnOnly => Ok(ResolvedProxy {
                    local_http_url: None,
                    exit_country: None,
                    latency_ms: None,
                }),
            };
        };

        let spec = ProxySpec::parse(raw_url)?;
        let (exit_country, latency_ms) =
            match probe_exit_country(&spec, &self.probe.host, self.probe.port, &self.probe.path)
                .await
            {
                Ok((country, ms)) => (country, Some(ms)),
                Err(err) => match policy {
                    EgressPolicy::ProxyOnly => return Err(err),
                    EgressPolicy::AllowDirect | EgressPolicy::ProxyWarnOnly => (None, None),
                },
            };

        if policy == EgressPolicy::ProxyOnly {
            match exit_country.as_deref() {
                Some("CN") => {
                    return Err(ProviderError::EgressBlocked(
                        "检测到代理出口位于中国大陆 (CN)，按防国内直连策略已阻止启动".into(),
                    ));
                }
                None => {
                    return Err(ProviderError::EgressBlocked(
                        "无法确认代理出口国家/地区，按防国内直连策略已阻止启动".into(),
                    ));
                }
                Some(_) => {}
            }
        }

        let local_http_url = self.get_or_start_bridge(raw_url, &spec).await?;
        Ok(ResolvedProxy {
            local_http_url: Some(local_http_url),
            exit_country,
            latency_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// 本地回环模拟 HTTP 代理，按需返回指定 `loc=XX` 出口国家。
    async fn spawn_mock_http_proxy(loc: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = format!("fl=1\nloc={loc}\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn blocks_cn_and_missing_proxy_under_proxy_only() {
        let resolver = LocalEgressResolver::new();
        // 未配置代理时必须拦截
        assert!(matches!(
            resolver.resolve(None, EgressPolicy::ProxyOnly).await,
            Err(ProviderError::EgressBlocked(_))
        ));

        // 出口为 CN 时必须拦截
        let cn_proxy = spawn_mock_http_proxy("CN").await;
        assert!(matches!(
            resolver
                .resolve(Some(&cn_proxy), EgressPolicy::ProxyOnly)
                .await,
            Err(ProviderError::EgressBlocked(_))
        ));

        // 出口为 US 时放行，并返回本机 fail-closed 回环桥地址
        let us_proxy = spawn_mock_http_proxy("US").await;
        let resolved = resolver
            .resolve(Some(&us_proxy), EgressPolicy::ProxyOnly)
            .await
            .expect("US proxy allowed");
        assert_eq!(resolved.exit_country.as_deref(), Some("US"));
        assert!(
            resolved
                .local_http_url
                .as_deref()
                .is_some_and(|u| u.starts_with("http://127.0.0.1:"))
        );
    }

    #[tokio::test]
    async fn loopback_bridge_is_fail_closed_when_upstream_dies() {
        let dead = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dead_addr = dead.local_addr().expect("addr");
        drop(dead);

        let resolver = LocalEgressResolver::new();
        let resolved = resolver
            .resolve(
                Some(&format!("http://{dead_addr}")),
                EgressPolicy::AllowDirect,
            )
            .await
            .expect("bridge starts");
        let bridge_addr = resolved
            .local_http_url
            .expect("url")
            .trim_start_matches("http://")
            .to_owned();

        let mut client = tokio::net::TcpStream::connect(&bridge_addr)
            .await
            .expect("connect bridge");
        client
            .write_all(
                b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n",
            )
            .await
            .expect("write");
        let mut resp = [0u8; 128];
        let n = client.read(&mut resp).await.expect("read");
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(
            text.starts_with("HTTP/1.1 502"),
            "上游代理断线时必须 fail-closed 返回 502，实际: {text}"
        );
    }
}
