//! 本机回环 fail-closed 代理桥：带独立随机鉴权凭据，将子进程 HTTP/HTTPS 代理请求转发给内存中的上游代理。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tracing::debug;

use crate::traits::ProviderError;

use super::spec::{
    HEADER_LIMIT, ProxyScheme, ProxySpec, UPSTREAM_TIMEOUT, connect_socks5, split_host_port,
};

const MAX_BRIDGE_CONNS: usize = 128;
const BAD_GATEWAY: &[u8] =
    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const PROXY_AUTH_REQUIRED: &[u8] =
    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"MeshAgent\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// 本机回环 fail-closed 代理桥：每个实例生成独立随机本地鉴权口令，防止同机其他进程盗用上游代理。
pub(super) struct LoopbackBridge {
    pub local_url: String,
    alive: Arc<AtomicBool>,
    cancel_tx: watch::Sender<bool>,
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
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let expected_auth = Arc::new(format!(
            "Basic {}",
            STANDARD.encode(format!("mesh:{secret}"))
        ));
        let alive = Arc::new(AtomicBool::new(true));
        let alive_task = Arc::clone(&alive);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let conns = Arc::new(Semaphore::new(MAX_BRIDGE_CONNS));

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((client, _)) => {
                            let Ok(permit) = Arc::clone(&conns).try_acquire_owned() else {
                                continue;
                            };
                            let spec = spec.clone();
                            let auth = Arc::clone(&expected_auth);
                            let mut conn_cancel = cancel_rx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                tokio::select! {
                                    biased;
                                    _ = conn_cancel.changed() => {}
                                    res = handle_bridge_conn(client, spec, &auth) => {
                                        if let Err(err) = res {
                                            debug!(error = %err, "本机代理桥连接已拦截或结束");
                                        }
                                    }
                                }
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
            alive_task.store(false, Ordering::Release);
        });
        Ok(Self {
            local_url: format!("http://mesh:{secret}@{addr}"),
            alive,
            cancel_tx,
            task,
        })
    }

    pub(super) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.task.is_finished()
    }
}

impl Drop for LoopbackBridge {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        self.alive.store(false, Ordering::Release);
        self.task.abort();
    }
}

async fn handle_bridge_conn(
    mut client: TcpStream,
    spec: ProxySpec,
    expected_auth: &str,
) -> Result<(), String> {
    let head = read_http_head(&mut client).await?;
    let head_text = String::from_utf8_lossy(&head);
    if !verify_local_proxy_auth(&head_text, expected_auth) {
        let _ = client.write_all(PROXY_AUTH_REQUIRED).await;
        return Err("本机代理桥鉴权未通过".into());
    }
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
        match forward_plain_http(&spec, &head_text, method, target).await {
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
    head_text: &str,
    method: &str,
    target: &str,
) -> Result<TcpStream, ProviderError> {
    let first_line = head_text.split("\r\n").next().unwrap_or("");
    let cleaned_headers = rebuild_http_headers(head_text);
    match spec.scheme {
        ProxyScheme::Http => {
            let mut upstream =
                tokio::time::timeout(UPSTREAM_TIMEOUT, TcpStream::connect(spec.addr()))
                    .await
                    .map_err(|_| ProviderError::EgressBlocked("连接上游 HTTP 代理超时".into()))?
                    .map_err(|e| {
                        ProviderError::EgressBlocked(format!("连接上游 HTTP 代理失败: {e}"))
                    })?;
            let auth = spec.basic_auth_header().unwrap_or_default();
            let req = format!(
                "{first_line}\r\n{cleaned_headers}{auth}Connection: close\r\nProxy-Connection: close\r\n\r\n"
            );
            upstream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| ProviderError::EgressBlocked(e.to_string()))?;
            Ok(upstream)
        }
        ProxyScheme::Socks5 => {
            let stripped = target.strip_prefix("http://").unwrap_or(target);
            let (host_port, path) = match stripped.find('/') {
                Some(idx) => (&stripped[..idx], &stripped[idx..]),
                None => (stripped, "/"),
            };
            let (host, port) =
                split_host_port(host_port, 80).map_err(ProviderError::EgressBlocked)?;
            let mut upstream = connect_socks5(spec, &host, port).await?;
            let rewritten =
                format!("{method} {path} HTTP/1.1\r\n{cleaned_headers}Connection: close\r\n\r\n");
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

fn verify_local_proxy_auth(head_text: &str, expected: &str) -> bool {
    for line in head_text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("proxy-authorization")
        {
            return ct_eq(v.trim(), expected);
        }
    }
    false
}

fn rebuild_http_headers(head_text: &str) -> String {
    let mut out = String::new();
    for line in head_text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, _)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("proxy-authorization")
                || key.eq_ignore_ascii_case("connection")
                || key.eq_ignore_ascii_case("proxy-connection")
            {
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

fn ct_eq(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}
