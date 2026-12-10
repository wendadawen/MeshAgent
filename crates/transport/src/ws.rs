//! 通用全双工 WebSocket 通道，供局域网直连与 WSS 中继共用。
//!
//! - 读写拆开后各自加锁，收发互不阻塞，并通过电平触发的 `watch` 通道在断链时可靠唤醒 `recv`。
//! - 显式构造 `rustls`（`ring` 后端 + `webpki-roots`）TLS 连接器，杜绝无默认 CryptoProvider 运行时崩溃。
//! - 单帧硬限 64 KiB（超长载荷按 RFC 6455 自动分片发送）并叠加 `LimitedStream` 读限额，根除 14 字节帧头触发 36 MiB 堆分配的攻击。

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::traits::{Channel, TransportError};

/// 完整消息最大字节数（覆盖 32 MiB 明文与 Noise 分片开销）。
pub(crate) const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;
/// 单 WebSocket 帧硬上限（64 KiB）：彻底封死 `tungstenite` 解析 14 字节帧头即预分配 36 MiB 的放大攻击。
pub(crate) const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
/// 控制通道（中继 `/hub`）单帧上限，仅承载几十字节 JSON 通知。
const CONTROL_WS_MESSAGE_BYTES: usize = 16 * 1024;
/// 握手与鉴权完成前的底层读入字节上限（足敷 TLS 证书链 + HTTP 升级 + Noise XX + Hello）。
pub(crate) const PRE_AUTH_READ_LIMIT: usize = 64 * 1024;
pub(crate) const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    cfg.max_write_buffer_size = MAX_WS_MESSAGE_BYTES;
    cfg
}

pub(crate) fn control_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(CONTROL_WS_MESSAGE_BYTES);
    cfg.write_buffer_size = 16 * 1024;
    cfg.max_write_buffer_size = 64 * 1024;
    cfg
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
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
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

/// 读字节限额流：在握手/鉴权完成前限制底层累计读入字节，配合 64 KiB 单帧上限双重防内存放大。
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
                "握手或鉴权前读取字节数超出安全上限",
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

pub(crate) type ClientSocket = WebSocketStream<MaybeTlsStream<LimitedStream<TcpStream>>>;
pub(crate) type ServerSocket = WebSocketStream<LimitedStream<TcpStream>>;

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
    let scheme = uri.scheme_str().unwrap_or("");
    if !matches!(scheme, "ws" | "wss") {
        return Err(TransportError::Connect(format!(
            "{display_target}: 不支持的协议 {scheme}"
        )));
    }
    let host = uri
        .host()
        .ok_or_else(|| TransportError::Connect(format!("{display_target}: 缺少主机名")))?;
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "wss" { 443 } else { 80 });
    let connect_host = if host.starts_with('[') && host.ends_with(']') {
        &host[1..host.len() - 1]
    } else {
        host
    };

    let tcp = tokio::time::timeout(WS_CONNECT_TIMEOUT, TcpStream::connect((connect_host, port)))
        .await
        .map_err(|_| TransportError::Connect(format!("{display_target}: TCP 连接超时")))?
        .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?;
    if scheme == "ws" && require_loopback_if_plain {
        let peer_ip = tcp
            .peer_addr()
            .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?
            .ip();
        if !peer_ip.is_loopback() {
            return Err(TransportError::Connect(format!(
                "{display_target}: 明文 ws:// 实际解析到非回环地址 {peer_ip}，已拒绝发送请求"
            )));
        }
    }
    let _ = tcp.set_nodelay(true);
    let (limited, budget) = LimitedStream::new(tcp, initial_read_limit);

    let connector = if scheme == "wss" {
        let cfg = match tls_cfg {
            Some(c) => c,
            None => default_tls_client_config()?,
        };
        Some(Connector::Rustls(cfg))
    } else {
        Some(Connector::Plain)
    };

    let (socket, _) = tokio::time::timeout(
        WS_CONNECT_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(req, limited, Some(config), connector),
    )
    .await
    .map_err(|_| TransportError::Connect(format!("{display_target}: WebSocket 握手超时")))?
    .map_err(|err| TransportError::Connect(format!("{display_target}: {err}")))?;

    Ok((socket, budget))
}

enum WsWriter {
    Client(SplitSink<ClientSocket, Message>),
    Server(SplitSink<ServerSocket, Message>),
}

enum WsReader {
    Client(SplitStream<ClientSocket>),
    Server(SplitStream<ServerSocket>),
}

impl WsWriter {
    async fn send(&mut self, message: Message) -> Result<(), WsError> {
        match self {
            Self::Client(sink) => sink.send(message).await,
            Self::Server(sink) => sink.send(message).await,
        }
    }

    async fn feed(&mut self, message: Message) -> Result<(), WsError> {
        match self {
            Self::Client(sink) => sink.feed(message).await,
            Self::Server(sink) => sink.feed(message).await,
        }
    }

    async fn flush(&mut self) -> Result<(), WsError> {
        match self {
            Self::Client(sink) => sink.flush().await,
            Self::Server(sink) => sink.flush().await,
        }
    }

    /// 按 `MAX_WS_FRAME_BYTES` 发送完整二进制消息（超过 64 KiB 自动拆成标准 RFC 6455 续传帧）。
    async fn send_binary_fragmented(&mut self, payload: Vec<u8>) -> Result<(), WsError> {
        if payload.len() <= MAX_WS_FRAME_BYTES {
            return self.send(Message::binary(payload)).await;
        }
        let total = payload.len();
        let mut offset = 0usize;
        while offset < total {
            let end = (offset + MAX_WS_FRAME_BYTES).min(total);
            let opcode = if offset == 0 {
                OpCode::Data(Data::Binary)
            } else {
                OpCode::Data(Data::Continue)
            };
            let is_final = end == total;
            let frame = Frame::message(payload[offset..end].to_vec(), opcode, is_final);
            self.feed(Message::Frame(frame)).await?;
            offset = end;
        }
        self.flush().await
    }
}

impl WsReader {
    async fn next(&mut self) -> Option<Result<Message, WsError>> {
        match self {
            Self::Client(stream) => stream.next().await,
            Self::Server(stream) => stream.next().await,
        }
    }
}

pub(crate) struct WsChannel {
    writer: Mutex<WsWriter>,
    reader: Mutex<WsReader>,
    peer: String,
    closed_tx: watch::Sender<bool>,
    read_budget: Option<Arc<AtomicUsize>>,
    on_unlock: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl WsChannel {
    pub(crate) fn from_client(
        socket: ClientSocket,
        peer: String,
        read_budget: Arc<AtomicUsize>,
    ) -> Self {
        let (sink, stream) = futures_util::StreamExt::split(socket);
        Self::from_halves(
            WsWriter::Client(sink),
            WsReader::Client(stream),
            peer,
            Some(read_budget),
            None,
        )
    }

    pub(crate) fn from_client_with_unlock(
        socket: ClientSocket,
        peer: String,
        read_budget: Arc<AtomicUsize>,
        on_unlock: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (sink, stream) = futures_util::StreamExt::split(socket);
        Self::from_halves(
            WsWriter::Client(sink),
            WsReader::Client(stream),
            peer,
            Some(read_budget),
            Some(on_unlock),
        )
    }

    pub(crate) fn from_server_with_unlock(
        socket: ServerSocket,
        peer: String,
        read_budget: Arc<AtomicUsize>,
        on_unlock: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (sink, stream) = futures_util::StreamExt::split(socket);
        Self::from_halves(
            WsWriter::Server(sink),
            WsReader::Server(stream),
            peer,
            Some(read_budget),
            Some(on_unlock),
        )
    }

    fn from_halves(
        writer: WsWriter,
        reader: WsReader,
        peer: String,
        read_budget: Option<Arc<AtomicUsize>>,
        on_unlock: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let (closed_tx, _) = watch::channel(false);
        Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            peer,
            closed_tx,
            read_budget,
            on_unlock,
        }
    }

    fn is_closed(&self) -> bool {
        *self.closed_tx.borrow()
    }

    fn mark_closed(&self) {
        let _ = self.closed_tx.send(true);
    }
}

struct SendDropGuard<'a> {
    closed_tx: &'a watch::Sender<bool>,
    armed: bool,
}

impl Drop for SendDropGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.closed_tx.send(true);
        }
    }
}

#[async_trait]
impl Channel for WsChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        if self.is_closed() {
            return Err(TransportError::Closed);
        }
        // 在等写锁与分片发送全过程挂起守卫：任一阶段被上层取消/丢弃均立刻触发 closed_tx 唤醒阻塞中的 recv()。
        let mut guard = SendDropGuard {
            closed_tx: &self.closed_tx,
            armed: true,
        };
        let mut writer = tokio::time::timeout(WS_WRITE_TIMEOUT, self.writer.lock())
            .await
            .map_err(|_| {
                self.mark_closed();
                TransportError::Io("等待 WebSocket 写锁超时".into())
            })?;
        if self.is_closed() {
            return Err(TransportError::Closed);
        }
        let res =
            tokio::time::timeout(WS_WRITE_TIMEOUT, writer.send_binary_fragmented(payload)).await;
        match res {
            Ok(Ok(())) => {
                guard.armed = false;
                Ok(())
            }
            Ok(Err(err)) => {
                self.mark_closed();
                Err(map_ws(err))
            }
            Err(_) => {
                self.mark_closed();
                Err(TransportError::Io("WebSocket 发送超时".into()))
            }
        }
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.is_closed() {
            return Err(TransportError::Closed);
        }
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
                None => {
                    self.mark_closed();
                    return Ok(None);
                }
                Some(Err(WsError::ConnectionClosed)) => {
                    self.mark_closed();
                    return Ok(None);
                }
                Some(Err(err)) => {
                    self.mark_closed();
                    return Err(map_ws(err));
                }
                Some(Ok(Message::Ping(_))) => {
                    // 若 send 正在持锁发送大帧，其内部 flush 会一并刷出 tungstenite 自动排队的 Pong，
                    // 不必在 2s 抢锁失败时误杀健康大帧传输；仅在写锁空闲时主动限时刷出。
                    if let Ok(mut writer) = self.writer.try_lock() {
                        match tokio::time::timeout(WS_WRITE_TIMEOUT, writer.flush()).await {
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
                    self.mark_closed();
                    return Ok(None);
                }
                Some(Ok(Message::Text(text))) => return Ok(Some(text.as_bytes().to_vec())),
                Some(Ok(Message::Binary(bytes))) => return Ok(Some(bytes.to_vec())),
            }
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed_tx.send_replace(true) {
            return Ok(());
        }
        let Ok(mut writer) = tokio::time::timeout(WS_CLOSE_TIMEOUT, self.writer.lock()).await
        else {
            return Ok(());
        };
        match tokio::time::timeout(WS_CLOSE_TIMEOUT, writer.send(Message::Close(None))).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) | Err(_) => Ok(()),
            Ok(Err(err)) => Err(map_ws(err)),
        }
    }

    fn peer_label(&self) -> String {
        self.peer.clone()
    }

    fn unlock_large_frames(&self) {
        if let Some(budget) = &self.read_budget {
            budget.store(usize::MAX, Ordering::Release);
        }
        if let Some(cb) = &self.on_unlock {
            cb();
        }
    }
}

fn map_ws(err: WsError) -> TransportError {
    match err {
        WsError::ConnectionClosed | WsError::AlreadyClosed => TransportError::Closed,
        other => TransportError::Io(other.to_string()),
    }
}
