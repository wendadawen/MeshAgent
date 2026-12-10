//! 中继连接防滥用守卫：首行预读流、读流量限额、可信反代客户端 IP 提取、单 IP 并发与频控、常量时间口令校验。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

const RATE_WINDOW: Duration = Duration::from_secs(60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TRACKED_IPS: usize = 4096;
/// 单 IP 同时活跃 `/link` 连接上限（已认证可复用至 32）。
pub(crate) const MAX_LINK_CONNS_PER_IP: usize = 32;
/// 单 IP 同时活跃「未解锁（预认证）」`/link` 上限，远小于 Hub 的 `MAX_INFLIGHT_BRIDGES` 防止单 IP 占满建桥槽。
pub(crate) const MAX_UNAUTH_LINKS_PER_IP: usize = 4;
/// 单非反代 IP 同时在途裸 TCP 预握手上限，防单机占满 `pre_handshake_slots`。
const MAX_RAW_HANDSHAKES_PER_IP: usize = 16;
/// 单 IP 每分钟 `/link` 握手请求上限。
const MAX_LINK_HANDSHAKES_PER_IP: usize = 60;
/// 单 IP 每分钟 `/hub` / `/bridge` 口令失败上限（超限后先拒 429 再校验，彻底封死暴力猜口令）。
const MAX_AUTH_FAILS_PER_IP: usize = 20;

/// 归一化 IP 限流键：IPv4-mapped IPv6 还原为 IPv4，IPv6 按 `/64` 网段聚合以防 `/128` 轮换绕过。
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// 握手与建桥阶段未认证 `/link` 的底层读入字节上限（48 KiB）。
pub(crate) const PRE_BRIDGE_READ_LIMIT: usize = 48 * 1024;
const MAX_REQUEST_LINE_BYTES: usize = 2048;

/// 在限定时间与字节内完整读取 HTTP 请求首行（直到 `\r\n`），杜绝 TCP 拆包绕过路由配置选择。
pub(crate) async fn read_request_line(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<(Vec<u8>, String), String> {
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 256];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&buf[..pos])
                .map_err(|_| "HTTP 首行包含非法 UTF-8".to_owned())?
                .to_owned();
            return Ok((buf, line));
        }
        if buf.len() >= MAX_REQUEST_LINE_BYTES {
            return Err("HTTP 首行超出安全上限".to_owned());
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("读取 HTTP 首行超时".to_owned());
        }
        let max_read = (MAX_REQUEST_LINE_BYTES - buf.len()).min(tmp.len());
        let n = tokio::time::timeout(remain, stream.read(&mut tmp[..max_read]))
            .await
            .map_err(|_| "读取 HTTP 首行超时".to_owned())?
            .map_err(|e| format!("读取 HTTP 首行失败: {e}"))?;
        if n == 0 {
            return Err("读取 HTTP 首行前连接关闭".to_owned());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// 带预读前缀的异步流：用于先完整读出 HTTP 首行判断 `/health` 与 `/hub`，再无损交回 `tokio-tungstenite`。
pub(crate) struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 底层 TCP 读字节限额流：在已认证 Hub 下发 `unlock` 前阻断未认证 `/link` 灌入超量字节。
pub(crate) struct LimitedStream<S> {
    inner: S,
    budget: Arc<AtomicUsize>,
}

impl<S> LimitedStream<S> {
    pub(crate) fn new(inner: S, initial_limit: usize) -> (Self, Arc<AtomicUsize>) {
        let budget = Arc::new(AtomicUsize::new(initial_limit));
        (
            Self {
                inner,
                budget: Arc::clone(&budget),
            },
            budget,
        )
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for LimitedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let remaining = self.budget.load(Ordering::Acquire);
        if remaining == usize::MAX {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        if remaining == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "未认证连接读入字节超出限额",
            )));
        }
        let max_take = buf.remaining().min(remaining);
        let slice = buf.initialize_unfilled_to(max_take);
        let mut sub = ReadBuf::new(slice);
        match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let n = sub.filled().len();
                buf.advance(n);
                let mut cur = self.budget.load(Ordering::Acquire);
                while cur != usize::MAX {
                    let next = cur.saturating_sub(n);
                    match self.budget.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for LimitedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 常量时间字节串比较（基于 `subtle::ConstantTimeEq`，避免编译器优化导致时序侧信道）。
pub(crate) fn ct_eq(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// 仅当 TCP 对端属于可信反代（如本机回环 Nginx / Caddy）时解析客户端真实 IP。
///
/// 逆序遍历所有 `X-Forwarded-For` 头并做有损 UTF-8 解码，避免单个 `0x80` 字节或多行头
/// 导致回退到可伪造的 `X-Real-IP`。
pub(crate) fn resolve_client_ip(
    peer_ip: IpAddr,
    req: &Request,
    trusted_proxies: &[IpAddr],
) -> IpAddr {
    let peer_ip = unmap_ipv4(peer_ip);
    let is_trusted = peer_ip.is_loopback() || trusted_proxies.contains(&peer_ip);
    if !is_trusted {
        return peer_ip;
    }
    let xff_headers: Vec<_> = req.headers().get_all("x-forwarded-for").iter().collect();
    if !xff_headers.is_empty() {
        for hdr in xff_headers.into_iter().rev() {
            let lossy = String::from_utf8_lossy(hdr.as_bytes());
            for raw in lossy.rsplit(',') {
                if let Ok(ip) = raw.trim().parse::<IpAddr>().map(unmap_ipv4)
                    && !ip.is_loopback()
                    && !trusted_proxies.contains(&ip)
                {
                    return ip;
                }
            }
        }
        return peer_ip;
    }
    if let Some(real_ip) = req
        .headers()
        .get("x-real-ip")
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map(unmap_ipv4)
    {
        return real_ip;
    }
    peer_ip
}

#[derive(Default)]
struct IpQuotaState {
    raw_handshakes: HashMap<IpAddr, usize>,
    active: HashMap<IpAddr, usize>,
    unauth_active: HashMap<IpAddr, usize>,
    handshakes: HashMap<IpAddr, VecDeque<Instant>>,
    auth_fails: HashMap<IpAddr, VecDeque<Instant>>,
    last_prune: Option<Instant>,
}

/// 单 IP 并发/频控与口令失败跟踪器（纯内存短临界区，不跨 `.await` 持锁，定期惰性清理降低锁竞争）。
#[derive(Default)]
pub(crate) struct IpGuard {
    inner: Mutex<IpQuotaState>,
}

pub(crate) struct RawHandshakePermit {
    guard: Arc<IpGuard>,
    ip: IpAddr,
}

impl Drop for RawHandshakePermit {
    fn drop(&mut self) {
        let mut state = self
            .guard
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        dec_counter(&mut state.raw_handshakes, self.ip);
    }
}

/// 未解锁 `/link` 槽位释放句柄：收到 Hub `unlock` 时可提前归还预认证配额，断连时兜底归还。
#[derive(Clone)]
pub(crate) struct UnauthLease {
    guard: Arc<IpGuard>,
    ip: IpAddr,
    released: Arc<AtomicBool>,
}

impl UnauthLease {
    pub(crate) fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            let mut state = self
                .guard
                .inner
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            dec_counter(&mut state.unauth_active, self.ip);
        }
    }
}

pub(crate) struct IpConnPermit {
    guard: Arc<IpGuard>,
    ip: IpAddr,
    unauth: UnauthLease,
}

impl IpConnPermit {
    pub(crate) fn unauth_lease(&self) -> UnauthLease {
        self.unauth.clone()
    }
}

impl Drop for IpConnPermit {
    fn drop(&mut self) {
        self.unauth.release();
        let mut state = self
            .guard
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        dec_counter(&mut state.active, self.ip);
    }
}

fn dec_counter(map: &mut HashMap<IpAddr, usize>, ip: IpAddr) {
    if let Some(cnt) = map.get_mut(&ip) {
        *cnt = cnt.saturating_sub(1);
        if *cnt == 0 {
            map.remove(&ip);
        }
    }
}

fn maybe_prune(state: &mut IpQuotaState, now: Instant) {
    let due = state
        .last_prune
        .is_none_or(|t| now.duration_since(t) >= PRUNE_INTERVAL);
    if !due {
        return;
    }
    prune_map(&mut state.handshakes, now);
    prune_map(&mut state.auth_fails, now);
    state.last_prune = Some(now);
}

fn prune_map(map: &mut HashMap<IpAddr, VecDeque<Instant>>, now: Instant) {
    map.retain(|_, q| {
        while q
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= RATE_WINDOW)
        {
            q.pop_front();
        }
        !q.is_empty()
    });
}

fn prune_bucket(q: &mut VecDeque<Instant>, now: Instant) {
    while q
        .front()
        .is_some_and(|ts| now.duration_since(*ts) >= RATE_WINDOW)
    {
        q.pop_front();
    }
}

fn cap_buckets(map: &mut HashMap<IpAddr, VecDeque<Instant>>, ip: IpAddr, now: Instant) {
    if !map.contains_key(&ip)
        && map.len() >= MAX_TRACKED_IPS
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
            .map(|(k, _)| *k)
    {
        map.remove(&oldest);
    }
}

impl IpGuard {
    /// 限制直连非反代 IP 的并发裸 TCP 预握手数；本机回环与可信反代豁免（由反代聚合多用户流量）。
    pub(crate) fn try_enter_raw_handshake(
        self: &Arc<Self>,
        peer_ip: IpAddr,
        trusted_proxies: &[IpAddr],
    ) -> Result<Option<RawHandshakePermit>, &'static str> {
        let peer_ip = unmap_ipv4(peer_ip);
        if peer_ip.is_loopback() || trusted_proxies.contains(&peer_ip) {
            return Ok(None);
        }
        let ip = normalize_ip(peer_ip);
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let cur = state.raw_handshakes.get(&ip).copied().unwrap_or(0);
        if cur >= MAX_RAW_HANDSHAKES_PER_IP {
            return Err("too many concurrent handshakes");
        }
        state.raw_handshakes.insert(ip, cur + 1);
        Ok(Some(RawHandshakePermit {
            guard: Arc::clone(self),
            ip,
        }))
    }

    pub(crate) fn try_enter_link(
        self: &Arc<Self>,
        raw_ip: IpAddr,
    ) -> Result<IpConnPermit, &'static str> {
        let ip = normalize_ip(raw_ip);
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        maybe_prune(&mut state, now);
        let cur = state.active.get(&ip).copied().unwrap_or(0);
        if cur >= MAX_LINK_CONNS_PER_IP {
            return Err("too many concurrent connections");
        }
        let cur_unauth = state.unauth_active.get(&ip).copied().unwrap_or(0);
        if cur_unauth >= MAX_UNAUTH_LINKS_PER_IP {
            return Err("too many pending unauthenticated links");
        }
        if let Some(q) = state.handshakes.get_mut(&ip) {
            prune_bucket(q, now);
            if q.len() >= MAX_LINK_HANDSHAKES_PER_IP {
                return Err("handshake rate limit exceeded");
            }
        }
        cap_buckets(&mut state.handshakes, ip, now);
        state.handshakes.entry(ip).or_default().push_back(now);
        state.active.insert(ip, cur + 1);
        state.unauth_active.insert(ip, cur_unauth + 1);
        let unauth = UnauthLease {
            guard: Arc::clone(self),
            ip,
            released: Arc::new(AtomicBool::new(false)),
        };
        Ok(IpConnPermit {
            guard: Arc::clone(self),
            ip,
            unauth,
        })
    }

    /// 校验 `/hub` / `/bridge` 口令前先判断是否已触发暴力猜口令封禁。
    pub(crate) fn is_auth_blocked(&self, raw_ip: IpAddr) -> bool {
        let ip = normalize_ip(raw_ip);
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        if let Some(q) = state.auth_fails.get_mut(&ip) {
            prune_bucket(q, now);
            return q.len() >= MAX_AUTH_FAILS_PER_IP;
        }
        false
    }

    pub(crate) fn record_auth_fail(&self, raw_ip: IpAddr) {
        let ip = normalize_ip(raw_ip);
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        maybe_prune(&mut state, now);
        cap_buckets(&mut state.auth_fails, ip, now);
        let q = state.auth_fails.entry(ip).or_default();
        prune_bucket(q, now);
        if q.len() < MAX_AUTH_FAILS_PER_IP {
            q.push_back(now);
        }
    }
}

pub(crate) fn bearer_token(req: &Request) -> Option<&str> {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty())
}

pub(crate) fn check_token(
    expected: Option<&str>,
    actual: Option<&str>,
) -> Result<(), ErrorResponse> {
    if let Some(secret) = expected
        && !actual.is_some_and(|candidate| ct_eq(candidate, secret))
    {
        return Err(http_reply(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    Ok(())
}

pub(crate) fn require_param(
    params: &HashMap<String, String>,
    key: &str,
) -> Result<String, ErrorResponse> {
    match params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(val) if val.len() <= 128 && val.bytes().all(|b| b.is_ascii_graphic()) => {
            Ok(val.to_string())
        }
        _ => Err(http_reply(StatusCode::BAD_REQUEST, "invalid query param")),
    }
}

pub(crate) fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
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

pub(crate) fn http_reply(status: StatusCode, body: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(body.to_string()));
    *resp.status_mut() = status;
    resp
}
