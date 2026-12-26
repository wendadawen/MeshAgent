//! 通用全双工 WebSocket 通道，供局域网直连与 WSS 中继共用。
//!
//! - 读写拆开后各自加锁，收发互不阻塞，并通过电平触发的 `watch` 通道在断链时可靠唤醒 `recv`。
//! - 显式构造 `rustls`（`ring` 后端 + `webpki-roots`）TLS 连接器，杜绝无默认 CryptoProvider 运行时崩溃。
//! - 单帧硬限 64 KiB（超长载荷按 RFC 6455 自动分片发送）并叠加 `LimitedStream` 读限额，根除 14 字节帧头触发 36 MiB 堆分配的攻击。

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::{Mutex, watch};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::crypto::{handshake_pinned_initiator, require_pinned_pub_key};
use crate::shared::{
    LimitedStream, WS_WRITE_TIMEOUT, configure_tcp_keepalive, send_fragmented_with_progress,
    unmap_ipv4, ws_config,
};
use crate::traits::{Channel, TransportError};

/// 握手与鉴权完成前的底层读入字节上限（足敷 TLS 证书链 + HTTP 升级 + Noise XX + Hello）。
pub(crate) const PRE_AUTH_READ_LIMIT: usize = 64 * 1024;
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_STAGGER: Duration = Duration::from_millis(250);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// 客户端和中继测试服务端使用相同的 TLS 后端，不修改进程全局配置。
#[allow(deprecated)]
pub(crate) fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// 构建显式绑定 `ring` 后端与 `webpki-roots` 的 `rustls::ClientConfig`（可附加测试根证书）。
pub(crate) fn build_tls_client_config(
    extra_roots: &[Vec<u8>],
) -> Result<Arc<rustls::ClientConfig>, TransportError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra_roots {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|err| TransportError::Connect(format!("加载附加 TLS 根证书失败: {err}")))?;
    }
    let cfg = rustls::ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| TransportError::Connect(format!("初始化 TLS 协议版本失败: {err}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

pub(crate) fn default_tls_client_config() -> Result<Arc<rustls::ClientConfig>, TransportError> {
    static DEFAULT_TLS: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    match DEFAULT_TLS.get_or_init(|| build_tls_client_config(&[]).map_err(|e| e.to_string())) {
        Ok(cfg) => Ok(Arc::clone(cfg)),
        Err(msg) => Err(TransportError::Connect(msg.clone())),
    }
}

type ClientSocket = WebSocketStream<MaybeTlsStream<LimitedStream<TcpStream>>>;

/// 明文 `ws://` 要求回环地址时，在建连前按 `unmap_ipv4` 过滤掉非回环候选地址，
/// 避免先向非回环 IP 发出真实 TCP 握手，同时兼容 `::ffff:127.0.0.1`。
fn filter_dial_addresses(
    addresses: impl IntoIterator<Item = SocketAddr>,
    require_loopback: bool,
) -> io::Result<Vec<SocketAddr>> {
    let mut any_resolved = false;
    let mut filtered = Vec::new();
    for addr in addresses {
        any_resolved = true;
        if !require_loopback || unmap_ipv4(addr.ip()).is_loopback() {
            filtered.push(addr);
        }
    }
    if filtered.is_empty() {
        if require_loopback && any_resolved {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "明文 ws:// 仅解析到非回环地址，已拒绝建立 TCP 连接",
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "DNS 未返回可用地址",
        ));
    }
    Ok(filtered)
}

/// 保留 DNS 首选地址族和族内顺序；失败立即补位，慢连接则错峰并发。胜出后其余拨号随集合释放。
async fn race_addresses<T, F>(
    addresses: impl Iterator<Item = SocketAddr>,
    mut connect: impl FnMut(SocketAddr) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut addresses = addresses.peekable();
    let v6_first = addresses.peek().is_some_and(SocketAddr::is_ipv6);
    let (primary, fallback): (Vec<_>, Vec<_>) = addresses.partition(|a| a.is_ipv6() == v6_first);
    let mut candidates = (0..primary.len().max(fallback.len()))
        .flat_map(move |i| [primary.get(i).copied(), fallback.get(i).copied()])
        .flatten()
        .peekable();
    let first = candidates
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "DNS 未返回可用地址"))?;
    let mut pending = FuturesUnordered::new();
    pending.push(connect(first));
    loop {
        let next_dial = Instant::now() + DIAL_STAGGER;
        tokio::select! {
            biased;
            Some(result) = pending.next() => match result {
                Ok(stream) => return Ok(stream),
                Err(err) if pending.is_empty() && candidates.peek().is_none() => return Err(err),
                Err(_) => {}
            },
            _ = sleep_until(next_dial), if candidates.peek().is_some() => {}
        }
        if let Some(addr) = candidates.next() {
            pending.push(connect(addr));
        }
    }
}

/// 带超时、协议头预校验、解析后回环复验、显式 `rustls` 连接器与握手期读限额的客户端 WebSocket 拨号。
pub(crate) async fn connect_client_ws<R>(
    request: R,
    config: WebSocketConfig,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    initial_read_limit: usize,
    require_loopback_if_plain: bool,
    display_target: &str,
) -> Result<(ClientSocket, Arc<AtomicUsize>), TransportError>
where
    R: IntoClientRequest + Unpin,
{
    let req = request
        .into_client_request()
        .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?;
    let uri = req.uri();
    let is_wss = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("wss"));
    let is_ws = uri
        .scheme_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("ws"));
    if !is_ws && !is_wss {
        let scheme = uri.scheme_str().unwrap_or("");
        return Err(TransportError::Connect(format!(
            "{display_target}: 不支持的协议 {scheme}"
        )));
    }
    let host = uri
        .host()
        .ok_or_else(|| TransportError::Connect(format!("{display_target}: 缺少主机名")))?;
    let port = uri.port_u16().unwrap_or(if is_wss { 443 } else { 80 });
    let connect_host = if host.starts_with('[') && host.ends_with(']') {
        &host[1..host.len() - 1]
    } else {
        host
    };

    // DNS、所有 TCP 尝试和 TLS/HTTP 升级共用一个截止时间。请求保留原域名用于 SNI 与 Host。
    let must_be_loopback = is_ws && require_loopback_if_plain;
    let deadline = Instant::now() + WS_CONNECT_TIMEOUT;
    let tcp = timeout_at(deadline, async {
        let addresses = lookup_host((connect_host, port)).await?;
        let candidates = filter_dial_addresses(addresses, must_be_loopback)?;
        race_addresses(candidates.into_iter(), TcpStream::connect).await
    })
    .await
    .map_err(|_| TransportError::Connect(format!("{display_target}: DNS 解析或 TCP 连接超时")))?
    .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?;
    if must_be_loopback {
        let peer_ip = unmap_ipv4(
            tcp.peer_addr()
                .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?
                .ip(),
        );
        if !peer_ip.is_loopback() {
            return Err(TransportError::Connect(format!(
                "{display_target}: 明文 ws:// 实际解析到非回环地址 {peer_ip}，已拒绝发送请求"
            )));
        }
    }
    configure_tcp_keepalive(&tcp);
    let (limited, budget) = LimitedStream::new(tcp, initial_read_limit);

    let connector = if is_wss {
        let cfg = match tls_cfg {
            Some(c) => c,
            None => default_tls_client_config()?,
        };
        Some(Connector::Rustls(cfg))
    } else {
        Some(Connector::Plain)
    };

    let (socket, _) = timeout_at(
        deadline,
        tokio_tungstenite::client_async_tls_with_config(req, limited, Some(config), connector),
    )
    .await
    .map_err(|_| TransportError::Connect(format!("{display_target}: WebSocket 握手超时")))?
    .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?;

    Ok((socket, budget))
}

/// 局域网直连与 WSS 中继共用的客户端加密 WebSocket 拨号：校验公钥钉扎、建连、Noise XX 握手并放行大帧。
pub(crate) async fn connect_encrypted_ws(
    url: &str,
    display_target: &str,
    peer_label: String,
    expected_pub_key: Option<&str>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    require_loopback_if_plain: bool,
) -> Result<Box<dyn Channel>, TransportError> {
    let pinned = require_pinned_pub_key(expected_pub_key)?;
    let (socket, budget) = connect_client_ws(
        url,
        ws_config(),
        tls_cfg,
        PRE_AUTH_READ_LIMIT,
        require_loopback_if_plain,
        display_target,
    )
    .await?;
    let raw: Box<dyn Channel> = Box::new(WsChannel::new(socket, peer_label, budget, None));
    let ch = handshake_pinned_initiator(raw, pinned).await?;
    ch.unlock_large_frames().await?;
    Ok(ch)
}

type UnlockCallback = Box<dyn Fn() -> BoxFuture<'static, Result<(), TransportError>> + Send + Sync>;

pub(crate) struct WsChannel<S> {
    writer: Mutex<SplitSink<WebSocketStream<S>, Message>>,
    reader: Mutex<SplitStream<WebSocketStream<S>>>,
    peer: String,
    closed_tx: watch::Sender<bool>,
    read_budget: Arc<AtomicUsize>,
    unlock_gate: Mutex<()>,
    on_unlock: Option<UnlockCallback>,
    created_at: Instant,
    last_write_us: Arc<AtomicU64>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsChannel<S> {
    pub(crate) fn new(
        socket: WebSocketStream<S>,
        peer: String,
        read_budget: Arc<AtomicUsize>,
        on_unlock: Option<UnlockCallback>,
    ) -> Self {
        let (writer, reader) = socket.split();
        Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            peer,
            closed_tx: watch::Sender::new(false),
            read_budget,
            unlock_gate: Mutex::new(()),
            on_unlock,
            created_at: Instant::now(),
            last_write_us: Arc::new(AtomicU64::new(0)),
        }
    }

    fn mark_closed(&self) -> bool {
        self.closed_tx.send_replace(true)
    }

    /// 被动关闭时协议栈已将回执排队；主动关闭才发起新握手。等锁和刷出共用收尾预算。
    async fn finish_close(&self, passive: bool) -> Result<(), TransportError> {
        if self.mark_closed() && !passive {
            return Ok(());
        }
        let result = timeout(WS_CLOSE_TIMEOUT, async {
            let mut writer = self.writer.lock().await;
            if passive {
                writer.flush().await
            } else {
                writer.close().await
            }
        })
        .await;
        match result {
            Ok(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) | Ok(Ok(())) | Err(_) => {
                Ok(())
            }
            Ok(Err(err)) => Err(map_ws(err)),
        }
    }
}

struct SendDropGuard<'a> {
    closed_tx: &'a watch::Sender<bool>,
    armed: bool,
}

impl Drop for SendDropGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.closed_tx.send_replace(true);
        }
    }
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Send + Unpin> Channel for WsChannel<S> {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        if *closed_rx.borrow() {
            return Err(TransportError::Closed);
        }
        // 先等写锁完成再武装置毒守卫，防止并发等待超时误杀正在健康发送长消息的一方。
        let mut writer = tokio::select! {
            biased;
            _ = closed_rx.changed() => return Err(TransportError::Closed),
            guard = timeout(crate::shared::WS_MESSAGE_TIMEOUT, self.writer.lock()) => {
                guard.map_err(|_| TransportError::Io("等待 WebSocket 写锁超时".into()))?
            }
        };
        let mut guard = SendDropGuard {
            closed_tx: &self.closed_tx,
            armed: true,
        };
        let created_at = self.created_at;
        let last_write_us = Arc::clone(&self.last_write_us);
        tokio::select! {
            biased;
            _ = closed_rx.changed() => return Err(TransportError::Closed),
            result = send_fragmented_with_progress(
                &mut *writer,
                payload.into(),
                Data::Binary,
                || {
                    let us = u64::try_from(created_at.elapsed().as_micros())
                        .unwrap_or(u64::MAX)
                        .max(1);
                    last_write_us.store(us, Ordering::Release);
                },
            ) => {
                result.map_err(map_ws)?;
            }
        }
        guard.armed = false;
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut closed_rx = self.closed_tx.subscribe();
        let mut reader = self.reader.lock().await;
        loop {
            if *closed_rx.borrow() {
                return Err(TransportError::Closed);
            }
            let item = tokio::select! {
                biased;
                _ = closed_rx.changed() => return Err(TransportError::Closed),
                item = reader.next() => item,
            };
            match item {
                None | Some(Err(WsError::ConnectionClosed)) => {
                    self.mark_closed();
                    return Ok(None);
                }
                Some(Err(err)) => {
                    self.mark_closed();
                    return Err(map_ws(err));
                }
                Some(Ok(Message::Ping(_))) => {
                    // 若 send 正在持锁发送大帧，其内部 flush 会一并刷出 tungstenite 自动排队的 Pong，
                    // 不必在 2s 抢锁失败时误杀健康大帧传输；仅在写锁空闲时主动限时刷出，并响应主动关闭信号。
                    if let Ok(mut writer) = self.writer.try_lock() {
                        let flushed = tokio::select! {
                            biased;
                            _ = closed_rx.changed() => return Err(TransportError::Closed),
                            res = timeout(WS_WRITE_TIMEOUT, writer.flush()) => res,
                        };
                        match flushed {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                self.mark_closed();
                                return Err(map_ws(err));
                            }
                            Err(_) => {
                                self.mark_closed();
                                return Err(TransportError::Io("WebSocket Pong 刷出超时".into()));
                            }
                        }
                    }
                }
                Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_))) => {
                    self.finish_close(true).await?;
                    return Ok(None);
                }
                Some(Ok(Message::Text(text))) => return Ok(Some(Vec::from(Bytes::from(text)))),
                Some(Ok(Message::Binary(bytes))) => return Ok(Some(Vec::from(bytes))),
            }
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.finish_close(false).await
    }

    fn close_now(&self) {
        self.mark_closed();
    }

    fn peer_label(&self) -> String {
        self.peer.clone()
    }

    async fn unlock_large_frames(&self) -> Result<(), TransportError> {
        if *self.closed_tx.borrow() {
            return Err(TransportError::Closed);
        }
        if self.read_budget.load(Ordering::Acquire) == usize::MAX {
            return Ok(());
        }
        let _guard = self.unlock_gate.lock().await;
        if *self.closed_tx.borrow() {
            return Err(TransportError::Closed);
        }
        if self.read_budget.load(Ordering::Acquire) == usize::MAX {
            return Ok(());
        }
        if let Some(cb) = &self.on_unlock {
            cb().await?;
        }
        if *self.closed_tx.borrow() {
            return Err(TransportError::Closed);
        }
        self.read_budget.store(usize::MAX, Ordering::Release);
        Ok(())
    }

    fn last_write_progress(&self) -> Option<Instant> {
        let us = self.last_write_us.load(Ordering::Acquire);
        (us > 0).then(|| self.created_at + Duration::from_micros(us))
    }
}

fn map_ws(err: WsError) -> TransportError {
    match err {
        WsError::ConnectionClosed | WsError::AlreadyClosed => TransportError::Closed,
        other => TransportError::Io(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::io::DuplexStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[test]
    fn filter_dial_addresses_blocks_non_loopback_and_accepts_mapped_ipv4_loopback() {
        let public = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 9), 8080));
        let v4_lo = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let v6_lo = SocketAddr::from((Ipv6Addr::LOCALHOST, 8080));
        let mapped_lo =
            SocketAddr::from(("::ffff:127.0.0.1".parse::<Ipv6Addr>().expect("v6"), 8080));

        let kept = filter_dial_addresses([public, mapped_lo, v4_lo, v6_lo], true)
            .expect("应仅保留回环及 IPv4-mapped 回环候选");
        assert_eq!(kept, vec![mapped_lo, v4_lo, v6_lo]);

        let only_public = filter_dial_addresses([public], true)
            .expect_err("明文回环模式下仅解析到公网地址必须在拨号前拒绝");
        assert_eq!(only_public.kind(), io::ErrorKind::PermissionDenied);

        let allow_all = filter_dial_addresses([public, v4_lo], false).expect("非强制回环应透传");
        assert_eq!(allow_all, vec![public, v4_lo]);
    }

    #[tokio::test]
    async fn stalled_ipv6_races_ipv4_and_loser_is_cancelled() {
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 1));
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 2));
        let other_v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 3));
        let mut attempts = Vec::new();
        let pending = Arc::new(());
        let start = Instant::now();
        let race = race_addresses([v6, other_v6, v4].into_iter(), |addr| {
            attempts.push(addr);
            let token = Arc::clone(&pending);
            async move {
                if addr.is_ipv6() {
                    std::future::pending::<()>().await;
                }
                drop(token);
                Ok(addr)
            }
        });
        let winner = timeout(Duration::from_secs(2), race)
            .await
            .expect("IPv4 未及时补位")
            .expect("拨号");
        assert_eq!(winner, v4);
        assert!(start.elapsed() >= DIAL_STAGGER);
        assert_eq!(attempts, [v6, v4]);
        assert_eq!(Arc::strong_count(&pending), 1, "慢拨号未被取消");
    }

    #[tokio::test]
    async fn immediate_failure_interleaves_families_without_waiting() {
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 2));
        let other_v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 3));
        let mut attempts = Vec::new();
        let race = race_addresses([v4, other_v4, v6].into_iter(), |addr| {
            attempts.push(addr);
            std::future::ready(Err::<(), _>(io::Error::from(
                io::ErrorKind::ConnectionRefused,
            )))
        });
        assert!(matches!(
            futures_util::poll!(Box::pin(race)),
            std::task::Poll::Ready(Err(_))
        ));
        assert_eq!(attempts, [v4, v6, other_v4]);
    }

    async fn pair() -> (WsChannel<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (local, peer) = tokio::io::duplex(256);
        let ws = WebSocketStream::from_raw_socket(local, Role::Server, None).await;
        let peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
        (
            WsChannel::new(
                ws,
                "测试".into(),
                Arc::new(AtomicUsize::new(usize::MAX)),
                None,
            ),
            peer,
        )
    }

    #[tokio::test]
    async fn passive_close_flushes_reply_and_stays_closed() {
        let (channel, mut peer) = pair().await;
        peer.close(None).await.expect("对端关闭");
        assert_eq!(channel.recv().await.expect("接收关闭"), None);
        let reply = timeout(Duration::from_secs(1), peer.next())
            .await
            .expect("未刷出回执");
        assert!(matches!(reply, Some(Ok(Message::Close(_)))));
        assert!(matches!(channel.recv().await, Err(TransportError::Closed)));
    }

    #[tokio::test]
    async fn active_close_persists_without_receivers_and_sends_close() {
        let (channel, mut peer) = pair().await;
        channel.close().await.expect("主动关闭");
        assert!(*channel.closed_tx.borrow());
        let close = timeout(Duration::from_secs(1), peer.next())
            .await
            .expect("未发送关闭帧");
        assert!(matches!(close, Some(Ok(Message::Close(_)))));
        assert!(matches!(
            channel.send(vec![1]).await,
            Err(TransportError::Closed)
        ));
    }

    #[tokio::test]
    async fn cancelled_write_stays_closed_without_subscribers() {
        let (channel, _peer) = pair().await;
        let mut send = channel.send(vec![7; 4096]);
        assert!(futures_util::poll!(&mut send).is_pending());
        drop(send);
        assert!(*channel.closed_tx.borrow());
        assert!(matches!(channel.recv().await, Err(TransportError::Closed)));
    }
}
