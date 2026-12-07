//! 出口防护解析器（实现 `EgressResolver`）：
//! 负责启动前出口国家探测、防国内直连强校验，以及本机 fail-closed 代理桥缓存复用。

mod bridge;
mod spec;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::traits::{EgressPolicy, EgressResolver, ProviderError, ResolvedProxy};

use bridge::LoopbackBridge;
use spec::{ProxySpec, probe_exit_country};

const DEFAULT_PROBE_HOST: &str = "www.cloudflare.com";
const DEFAULT_PROBE_PORT: u16 = 80;
const DEFAULT_PROBE_PATH: &str = "/cdn-cgi/trace";
/// 本地回环代理桥缓存上限，防止用户频繁切换或测试代理导致句柄永久累积。
const MAX_CACHED_BRIDGES: usize = 16;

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

struct CachedBridge {
    bridge: Arc<LoopbackBridge>,
    last_used: Instant,
}

/// 本地出口防护与代理桥管理器（Hub 全局共享一份，按上游代理 URL 复用本地回环桥）。
pub struct LocalEgressResolver {
    probe: ProbeTarget,
    bridges: Mutex<HashMap<String, CachedBridge>>,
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
        bridges.retain(|_, entry| entry.bridge.is_alive());
        if let Some(existing) = bridges.get_mut(key) {
            existing.last_used = Instant::now();
            return Ok(existing.bridge.local_url.clone());
        }
        if bridges.len() >= MAX_CACHED_BRIDGES
            && let Some(oldest_key) = bridges
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            bridges.remove(&oldest_key);
        }
        let started = Arc::new(LoopbackBridge::start(spec.clone()).await?);
        let url = started.local_url.clone();
        bridges.insert(
            key.to_owned(),
            CachedBridge {
                bridge: started,
                last_used: Instant::now(),
            },
        );
        Ok(url)
    }

    async fn probe_spec(
        &self,
        spec: &ProxySpec,
        policy: EgressPolicy,
        fail_on_probe_err: bool,
    ) -> Result<(Option<String>, Option<u32>), ProviderError> {
        let (exit_country, latency_ms) =
            match probe_exit_country(spec, &self.probe.host, self.probe.port, &self.probe.path)
                .await
            {
                Ok((country, ms)) => (country, Some(ms)),
                Err(err) => {
                    if fail_on_probe_err || policy == EgressPolicy::ProxyOnly {
                        return Err(err);
                    }
                    (None, None)
                }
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
        Ok((exit_country, latency_ms))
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
        let (exit_country, latency_ms) = self.probe_spec(&spec, policy, false).await?;
        let local_http_url = self.get_or_start_bridge(raw_url, &spec).await?;
        Ok(ResolvedProxy {
            local_http_url: Some(local_http_url),
            exit_country,
            latency_ms,
        })
    }

    async fn check_proxy(
        &self,
        proxy_url: &str,
        policy: EgressPolicy,
    ) -> Result<ResolvedProxy, ProviderError> {
        let raw = proxy_url.trim();
        if raw.is_empty() {
            return Err(ProviderError::EgressBlocked("代理地址不能为空".into()));
        }
        let spec = ProxySpec::parse(raw)?;
        let (exit_country, latency_ms) = self.probe_spec(&spec, policy, true).await?;
        Ok(ResolvedProxy {
            local_http_url: None,
            exit_country,
            latency_ms,
        })
    }

    async fn shutdown(&self) {
        self.bridges.lock().await.clear();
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
                .is_some_and(|u| u.starts_with("http://mesh:") && u.contains("@127.0.0.1:"))
        );
    }

    #[tokio::test]
    async fn loopback_bridge_requires_local_auth_and_is_fail_closed_when_upstream_dies() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;

        let dead = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dead_addr = dead.local_addr().expect("addr");
        drop(dead);

        let resolver = LocalEgressResolver::new();
        // check_proxy 对不可达代理即使非 ProxyOnly 也必须返回失败，且不常驻桥接
        assert!(
            resolver
                .check_proxy(&format!("http://{dead_addr}"), EgressPolicy::ProxyWarnOnly)
                .await
                .is_err()
        );

        let resolved = resolver
            .resolve(
                Some(&format!("http://{dead_addr}")),
                EgressPolicy::AllowDirect,
            )
            .await
            .expect("bridge starts");
        let full_url = resolved.local_http_url.expect("url");
        let (cred, bridge_addr) = full_url
            .trim_start_matches("http://")
            .split_once('@')
            .expect("auth@addr");

        // 1. 无本地 Proxy-Authorization 必须被 407 拦截（防同机进程蹭付费代理）
        let mut unauth = tokio::net::TcpStream::connect(bridge_addr)
            .await
            .expect("connect bridge");
        unauth
            .write_all(
                b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n",
            )
            .await
            .expect("write");
        let mut resp = [0u8; 128];
        let n = unauth.read(&mut resp).await.expect("read");
        let unauth_text = String::from_utf8_lossy(&resp[..n]);
        assert!(
            unauth_text.starts_with("HTTP/1.1 407"),
            "未鉴权本地请求必须返回 407，实际: {unauth_text}"
        );

        // 2. 携带合法本地 Proxy-Authorization 且上游断线时必须 fail-closed 返回 502
        let mut client = tokio::net::TcpStream::connect(bridge_addr)
            .await
            .expect("connect bridge");
        let auth_hdr = STANDARD.encode(cred);
        let req = format!(
            "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nProxy-Authorization: Basic {auth_hdr}\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.expect("write");
        let n = client.read(&mut resp).await.expect("read");
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(
            text.starts_with("HTTP/1.1 502"),
            "上游代理断线时必须 fail-closed 返回 502，实际: {text}"
        );
    }
}
