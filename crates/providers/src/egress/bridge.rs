//! 代理地址解析、上游 HTTP / SOCKS5 出口探测与本机 fail-closed 代理桥。

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing::debug;

use crate::traits::ProviderError;

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const HEADER_LIMIT: usize = 16 * 1024;
const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProxyScheme {
    Http,
    Socks5,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProxySpec {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
}

impl ProxySpec {
    /// 解析 `http://[user:pass@]host:port` 或 `socks5://[user:pass@]host:port`。
    pub(super) fn parse(raw: &str) -> Result<Self, ProviderError> {
        let trimmed = raw.trim();
        let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
            (ProxyScheme::Http, r)
        } else if let Some(r) = trimmed
            .strip_prefix("socks5://")
            .or_else(|| trimmed.strip_prefix("socks5h://"))
        {
            (ProxyScheme::Socks5, r)
        } else {
            return Err(ProviderError::EgressBlocked(
                "代理地址仅支持 http:// 或 socks5://".into(),
            ));
        };

        let authority = rest.split('/').next().unwrap_or("").trim();
        let (auth, host_port) = match authority.rsplit_once('@') {
            Some((cred, hp)) => {
                let (user, pass) = cred.split_once(':').unwrap_or((cred, ""));
                (Some((user.to_owned(), pass.to_owned())), hp)
            }
            None => (None, authority),
        };
        let (host, port_str) = host_port
            .rsplit_once(':')
            .ok_or_else(|| ProviderError::EgressBlocked("代理地址缺少端口号".into()))?;
        let host = host.trim().trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(ProviderError::EgressBlocked("代理主机名为空".into()));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| ProviderError::EgressBlocked(format!("代理端口非法: {port_str}")))?;
        Ok(Self {
            scheme,
            host: host.to_owned(),
            port,
            auth,
        })
    }

    pub(super) fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn basic_auth_header(&self) -> Option<String> {
        self.auth.as_ref().map(|(u, p)| {
            let encoded = STANDARD.encode(format!("{u}:{p}"));
            format!("Proxy-Authorization: Basic {encoded}\r\n")
        })
    }
}

/// 通过上游代理探测出口国家代码与延迟（毫秒）。
pub(super) async fn probe_exit_country(
    spec: &ProxySpec,
    probe_host: &str,
    probe_port: u16,
    probe_path: &str,
) -> Result<(Option<String>, u32), ProviderError> {
    let started = Instant::now();
    let response = tokio::time::timeout(
        PROBE_TIMEOUT,
        fetch_trace(spec, probe_host, probe_port, probe_path),
    )
    .await
    .map_err(|_| ProviderError::EgressBlocked("代理出口探测超时".into()))??;
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    Ok((parse_country_code(&response), latency_ms))
}

async fn fetch_trace(
    spec: &ProxySpec,
    probe_host: &str,
    probe_port: u16,
    probe_path: &str,
) -> Result<String, ProviderError> {
    let mut stream = match spec.scheme {
        ProxyScheme::Http => {
            let mut s = TcpStream::connect(spec.addr())
                .await
                .map_err(|e| ProviderError::EgressBlocked(format!("无法连接上游代理: {e}")))?;
            let auth = spec.basic_auth_header().unwrap_or_default();
            let target = if probe_port == 80 {
                format!("http://{probe_host}{probe_path}")
            } else {
                format!("http://{probe_host}:{probe_port}{probe_path}")
            };
            let req = format!(
                "GET {target} HTTP/1.1\r\nHost: {probe_host}\r\nUser-Agent: MeshAgent/0.2\r\nConnection: close\r\n{auth}\r\n"
            );
            s.write_all(req.as_bytes())
                .await
                .map_err(|e| ProviderError::EgressBlocked(format!("发送探测请求失败: {e}")))?;
            s
        }
        ProxyScheme::Socks5 => {
            let mut s = connect_socks5(spec, probe_host, probe_port).await?;
            let req = format!(
                "GET {probe_path} HTTP/1.1\r\nHost: {probe_host}\r\nUser-Agent: MeshAgent/0.2\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes())
                .await
                .map_err(|e| ProviderError::EgressBlocked(format!("发送探测请求失败: {e}")))?;
            s
        }
    };

    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    while buf.len() < HEADER_LIMIT {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ProviderError::EgressBlocked(format!("读取探测响应失败: {e}")))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status_ok = text
        .lines()
        .next()
        .is_some_and(|line| line.contains(" 200 "));
    if !status_ok {
        return Err(ProviderError::EgressBlocked(
            "上游代理返回非 200 状态，无法确认出口".into(),
        ));
    }
    Ok(text)
}

/// 从 Cloudflare `/cdn-cgi/trace` (`loc=US`) 或 JSON (`"countryCode":"US"`) 中提取两位国家码。
pub(super) fn parse_country_code(raw: &str) -> Option<String> {
    for line in raw.lines() {
        if let Some(code) = line.trim().strip_prefix("loc=") {
            let clean = code.trim().to_ascii_uppercase();
            if clean.len() == 2 && clean.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Some(clean);
            }
        }
    }
    if let Some(pos) = raw.find("\"countryCode\"")
        && let Some(rest) = raw[pos..].split_once(':')
    {
        let code = rest
            .1
            .trim()
            .trim_start_matches('"')
            .chars()
            .take(2)
            .collect::<String>()
            .to_ascii_uppercase();
        if code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Some(code);
        }
    }
    None
}

/// 本机回环 fail-closed 代理桥：把子进程 HTTP/HTTPS 代理请求强制转发给内存中的上游代理。
pub(super) struct LoopbackBridge {
    pub local_url: String,
    task: JoinHandle<()>,
}

impl LoopbackBridge {
    pub(super) async fn start(spec: ProxySpec) -> Result<Self, ProviderError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ProviderError::EgressBlocked(format!("启动本机代理桥失败: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| ProviderError::EgressBlocked(format!("读取代理桥地址失败: {e}")))?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                let spec = spec.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle_bridge_conn(client, spec).await {
                        debug!(error = %err, "本机代理桥连接已拦截或结束");
                    }
                });
            }
        });
        Ok(Self {
            local_url: format!("http://{addr}"),
            task,
        })
    }
}

impl Drop for LoopbackBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_bridge_conn(mut client: TcpStream, spec: ProxySpec) -> Result<(), String> {
    let head = read_http_head(&mut client).await?;
    let head_text = String::from_utf8_lossy(&head);
    let first_line = head_text.lines().next().ok_or("空请求")?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().ok_or("缺少方法")?;
    let target = parts.next().ok_or("缺少目标")?;

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        match connect_upstream_tunnel(&spec, &host, port).await {
            Ok(mut upstream) => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
            Err(err) => {
                let _ = client.write_all(BAD_GATEWAY).await;
                Err(err.to_string())
            }
        }
    } else {
        match forward_plain_http(&spec, &head, method, target).await {
            Ok(mut upstream) => {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                Ok(())
            }
            Err(err) => {
                let _ = client.write_all(BAD_GATEWAY).await;
                Err(err.to_string())
            }
        }
    }
}

async fn forward_plain_http(
    spec: &ProxySpec,
    raw_head: &[u8],
    method: &str,
    target: &str,
) -> Result<TcpStream, ProviderError> {
    match spec.scheme {
        ProxyScheme::Http => {
            let mut upstream =
                tokio::time::timeout(UPSTREAM_TIMEOUT, TcpStream::connect(spec.addr()))
                    .await
                    .map_err(|_| ProviderError::EgressBlocked("连接上游 HTTP 代理超时".into()))?
                    .map_err(|e| {
                        ProviderError::EgressBlocked(format!("连接上游 HTTP 代理失败: {e}"))
                    })?;
            if let Some(auth) = spec.basic_auth_header()
                && let Some(pos) = find_header_end(raw_head)
            {
                upstream
                    .write_all(&raw_head[..pos - 2])
                    .await
                    .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
                upstream
                    .write_all(auth.as_bytes())
                    .await
                    .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
                upstream
                    .write_all(&raw_head[pos - 2..])
                    .await
                    .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            } else {
                upstream
                    .write_all(raw_head)
                    .await
                    .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            }
            Ok(upstream)
        }
        ProxyScheme::Socks5 => {
            let stripped = target.strip_prefix("http://").unwrap_or(target);
            let (host_port, path) = match stripped.find('/') {
                Some(idx) => (&stripped[..idx], &stripped[idx..]),
                None => (stripped, "/"),
            };
            let (host, port) =
                split_host_port(host_port, 80).map_err(|e| ProviderError::EgressBlocked(e))?;
            let mut upstream = connect_socks5(spec, &host, port).await?;
            let text = String::from_utf8_lossy(raw_head);
            let rest = text.split_once("\r\n").map(|(_, r)| r).unwrap_or("\r\n");
            let rewritten = format!("{method} {path} HTTP/1.1\r\n{rest}");
            upstream
                .write_all(rewritten.as_bytes())
                .await
                .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            Ok(upstream)
        }
    }
}

async fn connect_upstream_tunnel(
    spec: &ProxySpec,
    host: &str,
    port: u16,
) -> Result<TcpStream, ProviderError> {
    match spec.scheme {
        ProxyScheme::Http => {
            let mut s = tokio::time::timeout(UPSTREAM_TIMEOUT, TcpStream::connect(spec.addr()))
                .await
                .map_err(|_| ProviderError::EgressBlocked("连接上游 HTTP 代理超时".into()))?
                .map_err(|e| {
                    ProviderError::EgressBlocked(format!("连接上游 HTTP 代理失败: {e}"))
                })?;
            let auth = spec.basic_auth_header().unwrap_or_default();
            let req =
                format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{auth}\r\n");
            s.write_all(req.as_bytes())
                .await
                .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            let head = read_http_head(&mut s)
                .await
                .map_err(ProviderError::EgressBlocked)?;
            let first = String::from_utf8_lossy(&head);
            if !first.lines().next().is_some_and(|l| l.contains(" 200 ")) {
                return Err(ProviderError::EgressBlocked(
                    "上游 HTTP 代理拒绝 CONNECT".into(),
                ));
            }
            Ok(s)
        }
        ProxyScheme::Socks5 => connect_socks5(spec, host, port).await,
    }
}

async fn connect_socks5(
    spec: &ProxySpec,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProviderError> {
    let mut s = tokio::time::timeout(UPSTREAM_TIMEOUT, TcpStream::connect(spec.addr()))
        .await
        .map_err(|_| ProviderError::EgressBlocked("连接上游 SOCKS5 代理超时".into()))?
        .map_err(|e| ProviderError::EgressBlocked(format!("连接上游 SOCKS5 代理失败: {e}")))?;

    if let Some((user, pass)) = &spec.auth {
        s.write_all(&[0x05, 0x01, 0x02])
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        let mut method = [0u8; 2];
        s.read_exact(&mut method)
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        if method != [0x05, 0x02] {
            return Err(ProviderError::EgressBlocked(
                "SOCKS5 代理拒绝账密认证".into(),
            ));
        }
        let ulen = u8::try_from(user.len())
            .map_err(|_| ProviderError::EgressBlocked("SOCKS5 用户名过长".into()))?;
        let plen = u8::try_from(pass.len())
            .map_err(|_| ProviderError::EgressBlocked("SOCKS5 密码过长".into()))?;
        let mut auth_buf = Vec::with_capacity(3 + user.len() + pass.len());
        auth_buf.push(0x01);
        auth_buf.push(ulen);
        auth_buf.extend_from_slice(user.as_bytes());
        auth_buf.push(plen);
        auth_buf.extend_from_slice(pass.as_bytes());
        s.write_all(&auth_buf)
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        let mut auth_resp = [0u8; 2];
        s.read_exact(&mut auth_resp)
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        if auth_resp[1] != 0x00 {
            return Err(ProviderError::EgressBlocked("SOCKS5 代理认证失败".into()));
        }
    } else {
        s.write_all(&[0x05, 0x01, 0x00])
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        let mut method = [0u8; 2];
        s.read_exact(&mut method)
            .await
            .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
        if method != [0x05, 0x00] {
            return Err(ProviderError::EgressBlocked("SOCKS5 代理要求认证".into()));
        }
    }

    let host_bytes = target_host.as_bytes();
    let hlen = u8::try_from(host_bytes.len())
        .map_err(|_| ProviderError::EgressBlocked("目标域名过长".into()))?;
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, hlen]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    s.write_all(&req)
        .await
        .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;

    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr)
        .await
        .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(ProviderError::EgressBlocked(format!(
            "SOCKS5 建连失败，错误码 {}",
            hdr[1]
        )));
    }
    let skip_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len)
                .await
                .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            usize::from(len[0]) + 2
        }
        _ => {
            return Err(ProviderError::EgressBlocked(
                "SOCKS5 返回未知地址类型".into(),
            ));
        }
    };
    let mut skip = vec![0u8; skip_len];
    s.read_exact(&mut skip)
        .await
        .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
    Ok(s)
}

async fn read_http_head(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while buf.len() < HEADER_LIMIT {
        let n = tokio::time::timeout(UPSTREAM_TIMEOUT, stream.read(&mut byte))
            .await
            .map_err(|_| "读取 HTTP 头超时".to_owned())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("连接在读取 HTTP 头前关闭".into());
        }
        buf.push(byte[0]);
        if find_header_end(&buf).is_some() {
            return Ok(buf);
        }
    }
    Err("HTTP 头超过大小上限".into())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn split_host_port(raw: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some((h, p)) = raw.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        let clean = h.trim_start_matches('[').trim_end_matches(']');
        if !clean.is_empty() {
            return Ok((clean.to_owned(), port));
        }
    }
    let clean = raw.trim();
    if clean.is_empty() {
        return Err("目标主机名为空".into());
    }
    Ok((clean.to_owned(), default_port))
}
