//! 代理地址解析、SOCKS5 握手与上游出口国家探测。

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::traits::ProviderError;

pub(super) const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
pub(super) const HEADER_LIMIT: usize = 16 * 1024;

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
    /// 解析 `http://[user:pass@]host:port` 或 `socks5://[user:pass@]host:port`（支持 IPv6 与百分号编码密码）。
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

        let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
        let (auth, host_port) = match authority.rsplit_once('@') {
            Some((cred, hp)) => {
                let (user, pass) = cred.split_once(':').unwrap_or((cred, ""));
                (Some((percent_decode(user), percent_decode(pass))), hp)
            }
            None => (None, authority),
        };
        let (host, port_str) = if let Some(after_open) = host_port.strip_prefix('[') {
            let (h, tail) = after_open
                .split_once(']')
                .ok_or_else(|| ProviderError::EgressBlocked("IPv6 代理地址格式无效".into()))?;
            let p = tail
                .strip_prefix(':')
                .ok_or_else(|| ProviderError::EgressBlocked("代理地址缺少端口号".into()))?;
            (h.trim(), p)
        } else {
            let (h, p) = host_port
                .rsplit_once(':')
                .ok_or_else(|| ProviderError::EgressBlocked("代理地址缺少端口号".into()))?;
            (h.trim(), p)
        };
        if host.is_empty() {
            return Err(ProviderError::EgressBlocked("代理主机名为空".into()));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| ProviderError::EgressBlocked("代理端口格式无效".into()))?;
        Ok(Self {
            scheme,
            host: host.to_owned(),
            port,
            auth,
        })
    }

    pub(super) fn addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(super) fn basic_auth_header(&self) -> Option<String> {
        self.auth.as_ref().map(|(u, p)| {
            let encoded = STANDARD.encode(format!("{u}:{p}"));
            format!("Proxy-Authorization: Basic {encoded}\r\n")
        })
    }
}

/// 通过上游代理探测出口国家代码与延迟（毫秒），仅解析响应正文防 Header 污染。
pub(super) async fn probe_exit_country(
    spec: &ProxySpec,
    probe_host: &str,
    probe_port: u16,
    probe_path: &str,
) -> Result<(Option<String>, u32), ProviderError> {
    let started = Instant::now();
    let body = tokio::time::timeout(
        PROBE_TIMEOUT,
        fetch_trace(spec, probe_host, probe_port, probe_path),
    )
    .await
    .map_err(|_| ProviderError::EgressBlocked("代理出口探测超时".into()))??;
    let latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    Ok((parse_country_code(&body), latency_ms))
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
    let body = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .map(|(_, b)| b)
        .unwrap_or("");
    Ok(body.to_owned())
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

/// 全流程限时 SOCKS5 握手建连（含可选账密认证）。
pub(super) async fn connect_socks5(
    spec: &ProxySpec,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProviderError> {
    tokio::time::timeout(
        UPSTREAM_TIMEOUT,
        connect_socks5_inner(spec, target_host, target_port),
    )
    .await
    .map_err(|_| ProviderError::EgressBlocked("SOCKS5 握手超时".into()))?
}

async fn connect_socks5_inner(
    spec: &ProxySpec,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, ProviderError> {
    let mut s = TcpStream::connect(spec.addr())
        .await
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

pub(super) fn split_host_port(raw: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(after_open) = raw.strip_prefix('[') {
        let (h, tail) = after_open.split_once(']').ok_or("IPv6 目标格式无效")?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| "目标端口无效")?,
            None => default_port,
        };
        return Ok((h.trim().to_owned(), port));
    }
    if let Some((h, p)) = raw.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
        && !h.trim().is_empty()
    {
        return Ok((h.trim().to_owned(), port));
    }
    let clean = raw.trim();
    if clean.is_empty() {
        return Err("目标主机名为空".into());
    }
    Ok((clean.to_owned(), default_port))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
