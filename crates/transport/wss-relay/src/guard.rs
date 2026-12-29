//! 中继连接防滥用守卫：首行预读流、读流量限额、可信反代客户端 IP 提取、单 IP 并发与频控、常量时间口令校验。

#[path = "guard_http.rs"]
mod http;
#[path = "guard_sha256.rs"]
mod sha256;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mesh_transport::shared::{is_valid_relay_id, normalize_ip, percent_decode, unmap_ipv4};
use subtle::ConstantTimeEq;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;

pub(crate) use http::{
    PrefixedStream, parse_raw_auth_headers, read_http_headers, read_request_line,
    reply_http_non_ws, try_acquire_or_503, wait_shutdown,
};

const RATE_WINDOW: Duration = Duration::from_secs(60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TRACKED_IPS: usize = 4096;
/// 单 IP 同时活跃 `/link` 连接上限（已认证可复用至 32）。
pub(crate) const MAX_LINK_CONNS_PER_IP: usize = 32;
/// 单 IP 同时活跃「未解锁（预认证）」`/link` 上限，放宽至 12 以容忍 8 路重连风暴且仍远小于 Hub 建桥并发上限。
pub(crate) const MAX_UNAUTH_LINKS_PER_IP: usize = 12;
/// 单非反代 IP 同时在途裸 TCP 预握手上限，防单机占满 `pre_handshake_slots`。
const MAX_RAW_HANDSHAKES_PER_IP: usize = 16;
/// 单 IP 每分钟 `/link` 握手请求上限。
const MAX_LINK_HANDSHAKES_PER_IP: usize = 60;
/// 单 IP 每分钟 `/hub` / `/bridge` 口令失败上限（超限后先拒 429 再校验，彻底封死暴力猜口令）。
const MAX_AUTH_FAILS_PER_IP: usize = 20;

/// 握手与建桥阶段未认证 `/link` 的底层读入字节上限（48 KiB）。
pub(crate) const PRE_BRIDGE_READ_LIMIT: usize = 48 * 1024;

/// 从可信反向代理提取客户端真实 IP 时信任的请求头来源。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClientIpHeader {
    /// 保守默认：忽略转发头，始终使用 TCP 对端地址 `peer_ip`。
    #[default]
    Peer,
    /// 仅解析 `X-Forwarded-For`（逆序剥离可信代理，遇首个非法项立即回退 `peer_ip`，绝不回退 `X-Real-IP`）。
    XForwardedFor,
    /// 仅解析 `X-Real-IP`（忽略可能被客户端伪造透传的 `X-Forwarded-For`）。
    XRealIp,
}

impl ClientIpHeader {
    /// 解析环境变量 `RELAY_CLIENT_IP_HEADER`（支持 `peer` / `x-forwarded-for` / `x-real-ip`）。
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "peer" => Ok(Self::Peer),
            "x-forwarded-for" => Ok(Self::XForwardedFor),
            "x-real-ip" => Ok(Self::XRealIp),
            other => Err(format!(
                "RELAY_CLIENT_IP_HEADER 值非法: {other}（仅支持 peer / x-forwarded-for / x-real-ip）"
            )),
        }
    }
}

/// 定长摘要常量时间比较：双方先经 SHA-256 映射到 32 字节摘要再调用 `ConstantTimeEq`，消除口令长度时序泄漏。
pub(crate) fn ct_eq(left: &str, right: &str) -> bool {
    let lh = sha256::sha256(left.as_bytes());
    let rh = sha256::sha256(right.as_bytes());
    bool::from(lh.ct_eq(&rh))
}

fn is_trusted_proxy(ip: IpAddr, trusted_proxies: &[IpAddr]) -> bool {
    let ip = unmap_ipv4(ip);
    trusted_proxies.iter().any(|&proxy| unmap_ipv4(proxy) == ip)
}

/// 解析转发头中的客户端 IP，兼容纯 IP、`IPv4:port`、`[IPv6]` 与 `[IPv6]:port` 并归一化 IPv4-mapped IPv6。
/// 使用 `trim_ascii()` 避免 Unicode NBSP（`\u{00A0}`）被误当作空白跳过（V50-726）。
fn parse_forwarded_ip(raw: &str) -> Option<IpAddr> {
    let s = raw.trim_ascii();
    if s.is_empty() {
        return None;
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(unmap_ipv4(ip));
    }
    if let Ok(sock) = s.parse::<SocketAddr>() {
        return Some(unmap_ipv4(sock.ip()));
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        return inner
            .parse::<Ipv6Addr>()
            .ok()
            .map(|v6| unmap_ipv4(IpAddr::V6(v6)));
    }
    None
}

/// 仅当 TCP 对端属于可信反代且显式指定转发头模式时解析客户端真实 IP。
///
/// - `ClientIpHeader::Peer`（默认）：始终使用 `peer_ip`，防止未显式配置时信任客户端伪造头；
/// - `ClientIpHeader::XForwardedFor`：逆序遍历所有非空 `X-Forwarded-For` 头，遇首个非法项立即回退 `peer_ip`，绝不回退 `X-Real-IP`；
/// - `ClientIpHeader::XRealIp`：仅读取最后一个 `X-Real-IP` 头，彻底忽略可能被客户端伪造透传的 `X-Forwarded-For`。
pub(crate) fn resolve_client_ip(
    peer_ip: IpAddr,
    req: &Request,
    trusted_proxies: &[IpAddr],
    header_mode: ClientIpHeader,
) -> IpAddr {
    let xff: Vec<&[u8]> = req
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .map(|h| h.as_bytes())
        .collect();
    let x_real_ip: Vec<&[u8]> = req
        .headers()
        .get_all("x-real-ip")
        .iter()
        .map(|h| h.as_bytes())
        .collect();
    resolve_client_ip_from_headers(peer_ip, &xff, &x_real_ip, trusted_proxies, header_mode)
}

pub(crate) fn resolve_client_ip_from_headers(
    peer_ip: IpAddr,
    xff_headers: &[&[u8]],
    x_real_ip_headers: &[&[u8]],
    trusted_proxies: &[IpAddr],
    header_mode: ClientIpHeader,
) -> IpAddr {
    let peer_ip = unmap_ipv4(peer_ip);
    if header_mode == ClientIpHeader::Peer {
        return peer_ip;
    }
    let is_trusted = peer_ip.is_loopback() || is_trusted_proxy(peer_ip, trusted_proxies);
    if !is_trusted {
        return peer_ip;
    }
    match header_mode {
        ClientIpHeader::Peer => peer_ip,
        ClientIpHeader::XForwardedFor => {
            for hdr in xff_headers.iter().rev() {
                // 仅按 ASCII 空白判定空头，杜绝尾随 NBSP（\xc2\xa0）被跳过并继续信任前一行伪造头。
                if hdr.trim_ascii().is_empty() {
                    continue;
                }
                let lossy = String::from_utf8_lossy(hdr);
                for raw in lossy.rsplit(',') {
                    let Some(ip) = parse_forwarded_ip(raw) else {
                        return peer_ip;
                    };
                    if !ip.is_loopback() && !is_trusted_proxy(ip, trusted_proxies) {
                        return ip;
                    }
                }
            }
            peer_ip
        }
        ClientIpHeader::XRealIp => {
            let Some(hdr) = x_real_ip_headers
                .iter()
                .rev()
                .find(|h| !h.trim_ascii().is_empty())
            else {
                return peer_ip;
            };
            let lossy = String::from_utf8_lossy(hdr);
            let Some(ip) = parse_forwarded_ip(&lossy) else {
                return peer_ip;
            };
            if !ip.is_loopback() && !is_trusted_proxy(ip, trusted_proxies) {
                ip
            } else {
                peer_ip
            }
        }
    }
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
        prune_bucket(q, now);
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

fn cap_buckets(
    map: &mut HashMap<IpAddr, VecDeque<Instant>>,
    ip: IpAddr,
    now: Instant,
    full_threshold: usize,
) {
    if map.contains_key(&ip) || map.len() < MAX_TRACKED_IPS {
        return;
    }
    // 驱逐前先清理已过期桶，避免陈旧记录把未到期的已封禁桶提前挤出。
    prune_map(map, now);
    if map.len() >= MAX_TRACKED_IPS
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, q)| (q.len() >= full_threshold, q.back().copied().unwrap_or(now)))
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
        if peer_ip.is_loopback() || is_trusted_proxy(peer_ip, trusted_proxies) {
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
        cap_buckets(&mut state.handshakes, ip, now, MAX_LINK_HANDSHAKES_PER_IP);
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
        cap_buckets(&mut state.auth_fails, ip, now, MAX_AUTH_FAILS_PER_IP);
        let q = state.auth_fails.entry(ip).or_default();
        prune_bucket(q, now);
        if q.len() < MAX_AUTH_FAILS_PER_IP {
            q.push_back(now);
        }
    }
}

pub(crate) fn bearer_token(req: &Request) -> Option<&str> {
    let mut values = req.headers().get_all(AUTHORIZATION).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    first
        .to_str()
        .ok()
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
        Some(val) if is_valid_relay_id(val) => Ok(val.to_string()),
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

pub(crate) fn http_reply(status: StatusCode, body: &str) -> ErrorResponse {
    let mut resp = ErrorResponse::new(Some(body.to_string()));
    *resp.status_mut() = status;
    resp
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
