//! 仅作用于单个临时测试子进程的本机回环 HTTP CONNECT 代理。
//! 不修改宿主机网络、系统代理或防火墙，也不会影响同一测试中的对端会话。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamProxy {
    pub addr: String,
    pub auth_header: Option<String>,
}

/// 从环境读取宿主机上游代理。仅支持直连或 `http://` 上游代理，不静默忽略不支持的协议。
pub fn upstream_from_env() -> Result<Option<UpstreamProxy>> {
    for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return parse_upstream_proxy(Some(trimmed));
            }
        }
    }
    Ok(None)
}

pub fn parse_upstream_proxy(raw: Option<&str>) -> Result<Option<UpstreamProxy>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(rest) = raw.strip_prefix("http://") else {
        let scheme = raw.split("://").next().unwrap_or(raw);
        return Err(
            format!("受控断流代理仅支持直连或 http:// 上游代理，暂不支持 {scheme}://").into(),
        );
    };
    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        return Err("上游代理地址缺少主机名".into());
    }
    let (auth_header, host_port) = match authority.rsplit_once('@') {
        Some((creds, hp)) => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
            (Some(format!("Basic {encoded}")), hp)
        }
        None => (None, authority),
    };
    let addr = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };
    Ok(Some(UpstreamProxy { addr, auth_header }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProxyState {
    blocked: bool,
    cut_epoch: u64,
}

struct Shared {
    state_tx: watch::Sender<ProxyState>,
    connects: AtomicUsize,
    blocked: AtomicUsize,
    severed: AtomicUsize,
    active: AtomicUsize,
    drained: Notify,
    upstream: Option<UpstreamProxy>,
}

struct ActiveGuard {
    shared: Arc<Shared>,
}

impl ActiveGuard {
    fn enter(shared: Arc<Shared>) -> Self {
        shared.active.fetch_add(1, Ordering::SeqCst);
        Self { shared }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if self.shared.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.shared.drained.notify_waiters();
        }
    }
}

/// 进程级受控断流代理：按需切断所有当前活动隧道并拒绝重连，恢复后再放行新连接。
pub struct FaultProxy {
    port: u16,
    shared: Arc<Shared>,
    accept_task: JoinHandle<()>,
}

impl FaultProxy {
    pub async fn bind(upstream: Option<UpstreamProxy>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (state_tx, _) = watch::channel(ProxyState {
            blocked: false,
            cut_epoch: 0,
        });
        let shared = Arc::new(Shared {
            state_tx,
            connects: AtomicUsize::new(0),
            blocked: AtomicUsize::new(0),
            severed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            drained: Notify::new(),
            upstream,
        });
        let loop_shared = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_shared = Arc::clone(&loop_shared);
                tokio::spawn(async move {
                    let _ = handle_client(stream, conn_shared).await;
                });
            }
        });
        Ok(Self {
            port,
            shared,
            accept_task,
        })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn connect_count(&self) -> usize {
        self.shared.connects.load(Ordering::SeqCst)
    }

    pub fn blocked_count(&self) -> usize {
        self.shared.blocked.load(Ordering::SeqCst)
    }

    /// 切断当前所有活跃隧道并拒绝后续重连，等待活动隧道全部关闭后返回本次切断条数。
    pub async fn cut_and_block(&self) -> Result<usize> {
        let before = self.shared.severed.load(Ordering::SeqCst);
        let notified = self.shared.drained.notified();
        self.shared.state_tx.send_modify(|s| {
            s.blocked = true;
            s.cut_epoch += 1;
        });
        if self.shared.active.load(Ordering::SeqCst) > 0 {
            timeout(Duration::from_secs(3), notified)
                .await
                .map_err(|_| "等待受控代理隧道关闭超时")?;
        }
        Ok(self.shared.severed.load(Ordering::SeqCst) - before)
    }

    /// 恢复代理转发，允许目标会话续聊重新建立连接。
    pub fn restore(&self) {
        self.shared.state_tx.send_modify(|s| {
            s.blocked = false;
        });
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        self.accept_task.abort();
        self.shared.state_tx.send_modify(|s| {
            s.blocked = true;
            s.cut_epoch += 1;
        });
    }
}

async fn handle_client(mut client: TcpStream, shared: Arc<Shared>) -> Result {
    let mut rx = shared.state_tx.subscribe();
    let start_state = *rx.borrow();
    if start_state.blocked {
        shared.blocked.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    let (head, leftover) = read_http_head(&mut client).await?;
    let Some(authority) = parse_connect_target(&head) else {
        let _ = client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
            .await;
        return Ok(());
    };
    if rx.borrow().blocked {
        shared.blocked.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    let mut upstream = tokio::select! {
        res = connect_upstream(&authority, shared.upstream.as_ref()) => res?,
        _ = rx.wait_for(|s| s.cut_epoch > start_state.cut_epoch || s.blocked) => {
            shared.blocked.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
    };
    if rx.borrow().blocked {
        shared.blocked.fetch_add(1, Ordering::SeqCst);
        return Ok(());
    }
    let start_epoch = rx.borrow().cut_epoch;
    let _active = ActiveGuard::enter(Arc::clone(&shared));
    shared.connects.fetch_add(1, Ordering::SeqCst);
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
    }
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        _ = rx.wait_for(|s| s.cut_epoch > start_epoch) => {
            shared.severed.fetch_add(1, Ordering::SeqCst);
        }
    }
    Ok(())
}

async fn connect_upstream(authority: &str, upstream: Option<&UpstreamProxy>) -> Result<TcpStream> {
    let Some(proxy) = upstream else {
        return Ok(timeout(IO_TIMEOUT, TcpStream::connect(authority)).await??);
    };
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect(&proxy.addr)).await??;
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = &proxy.auth_header {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    timeout(IO_TIMEOUT, stream.write_all(req.as_bytes())).await??;
    let (head, _) = read_http_head(&mut stream).await?;
    let status = head.lines().next().unwrap_or("");
    if !status.contains(" 200") {
        return Err(format!("上游代理拒绝 CONNECT：{status}").into());
    }
    Ok(stream)
}

async fn read_http_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        let n = timeout(IO_TIMEOUT, stream.read(&mut chunk)).await??;
        if n == 0 {
            return Err("连接在请求头完成前关闭".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = find_header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let leftover = buf[end + 4..].to_vec();
            return Ok((head, leftover));
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("HTTP 代理请求头超长".into());
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_connect_target(head: &str) -> Option<String> {
    let mut parts = head.lines().next()?.split_whitespace();
    if parts.next()? != "CONNECT" {
        return None;
    }
    let target = parts.next()?;
    (!target.is_empty() && target.contains(':')).then(|| target.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_echo_server() -> Result<(String, JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?.to_string();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Ok((addr, handle))
    }

    async fn open_tunnel(proxy_url: &str, target: &str) -> Result<TcpStream> {
        let proxy_addr = proxy_url.trim_start_matches("http://");
        let mut s = TcpStream::connect(proxy_addr).await?;
        let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        s.write_all(req.as_bytes()).await?;
        let (head, _) = read_http_head(&mut s).await?;
        if !head.starts_with("HTTP/1.1 200") {
            return Err(format!("CONNECT 失败：{head}").into());
        }
        Ok(s)
    }

    #[test]
    fn parses_http_and_rejects_unsupported_upstream_schemes() -> Result {
        assert_eq!(parse_upstream_proxy(None)?, None);
        assert_eq!(parse_upstream_proxy(Some("   "))?, None);
        let parsed = parse_upstream_proxy(Some("http://127.0.0.1:7890/"))?
            .ok_or("应解析出 http 上游代理")?;
        assert_eq!(parsed.addr, "127.0.0.1:7890");
        assert_eq!(parsed.auth_header, None);
        let with_auth = parse_upstream_proxy(Some("http://u:p@127.0.0.1:8080"))?
            .ok_or("应解析出带凭据的 http 上游代理")?;
        assert_eq!(with_auth.addr, "127.0.0.1:8080");
        assert!(with_auth.auth_header.is_some());
        assert!(parse_upstream_proxy(Some("socks5://127.0.0.1:1080")).is_err());
        assert!(parse_upstream_proxy(Some("https://proxy.example:443")).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cuts_only_proxied_tunnel_and_restores_cleanly() -> Result {
        let (echo_addr, echo_task) = spawn_echo_server().await?;
        let proxy = FaultProxy::bind(None).await?;

        let mut proxied = open_tunnel(&proxy.url(), &echo_addr).await?;
        let mut direct_peer = TcpStream::connect(&echo_addr).await?;

        let mut buf = [0u8; 4];
        proxied.write_all(b"ping").await?;
        timeout(IO_TIMEOUT, proxied.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"ping");
        assert_eq!(proxy.connect_count(), 1);

        // 切断并阻断受控代理：仅目标隧道中断，直连对端不受影响。
        let cut = proxy.cut_and_block().await?;
        assert_eq!(cut, 1);
        assert_eq!(timeout(IO_TIMEOUT, proxied.read(&mut buf)).await??, 0);

        // 阻断期间新重连必须失败。
        assert!(open_tunnel(&proxy.url(), &echo_addr).await.is_err());
        assert!(proxy.blocked_count() >= 1);

        // 对端会话的独立连接依然正常收发。
        direct_peer.write_all(b"peer").await?;
        timeout(IO_TIMEOUT, direct_peer.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"peer");

        // 恢复后目标会话可以重新建连续聊。
        proxy.restore();
        let mut resumed = open_tunnel(&proxy.url(), &echo_addr).await?;
        resumed.write_all(b"back").await?;
        timeout(IO_TIMEOUT, resumed.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"back");
        assert_eq!(proxy.connect_count(), 2);

        echo_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn chains_through_upstream_http_proxy() -> Result {
        let (echo_addr, echo_task) = spawn_echo_server().await?;
        let upstream = FaultProxy::bind(None).await?;
        let cfg = parse_upstream_proxy(Some(&upstream.url()))?;
        let downstream = FaultProxy::bind(cfg).await?;

        let mut s = open_tunnel(&downstream.url(), &echo_addr).await?;
        let mut buf = [0u8; 2];
        s.write_all(b"ok").await?;
        timeout(IO_TIMEOUT, s.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"ok");
        assert_eq!(upstream.connect_count(), 1);
        assert_eq!(downstream.connect_count(), 1);

        assert_eq!(downstream.cut_and_block().await?, 1);
        assert_eq!(timeout(IO_TIMEOUT, s.read(&mut buf)).await??, 0);
        // 上游代理本身未被阻断，其他进程仍可通过它直连。
        let mut other = open_tunnel(&upstream.url(), &echo_addr).await?;
        other.write_all(b"up").await?;
        timeout(IO_TIMEOUT, other.read_exact(&mut buf)).await??;
        assert_eq!(&buf, b"up");

        echo_task.abort();
        Ok(())
    }
}
