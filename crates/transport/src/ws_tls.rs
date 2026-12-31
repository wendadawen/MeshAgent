//! 基于已引入 `rustls` 的轻量异步 TLS 客户端流，使 `DeferCloseStream` 可直接叠加于解密后的 WebSocket 字节流之上，
//! 无需额外引入 `tokio-rustls` 生产依赖或改动 `Cargo.lock`。

use std::future::poll_fn;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::ClientConnection;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 明文或 TLS 解密后的客户端底层传输流。
pub(crate) enum MaybeTlsClientStream<S> {
    Plain(S),
    Rustls(Box<RustlsClientStream<S>>),
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for MaybeTlsClientStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_read(cx, buf),
            Self::Rustls(tls) => Pin::new(&mut **tls).poll_read(cx, buf),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for MaybeTlsClientStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_write(cx, buf),
            Self::Rustls(tls) => Pin::new(&mut **tls).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_flush(cx),
            Self::Rustls(tls) => Pin::new(&mut **tls).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(io) => Pin::new(io).poll_shutdown(cx),
            Self::Rustls(tls) => Pin::new(&mut **tls).poll_shutdown(cx),
        }
    }
}

struct SyncReadAdapter<'a, 'b, S> {
    io: &'a mut S,
    cx: &'a mut Context<'b>,
}

impl<S: AsyncRead + Unpin> Read for SyncReadAdapter<'_, '_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_buf = ReadBuf::new(buf);
        match Pin::new(&mut *self.io).poll_read(self.cx, &mut read_buf) {
            Poll::Ready(Ok(())) => Ok(read_buf.filled().len()),
            Poll::Ready(Err(err)) => Err(err),
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
}

struct SyncWriteAdapter<'a, 'b, S> {
    io: &'a mut S,
    cx: &'a mut Context<'b>,
}

impl<S: AsyncWrite + Unpin> Write for SyncWriteAdapter<'_, '_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match Pin::new(&mut *self.io).poll_write(self.cx, buf) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match Pin::new(&mut *self.io).poll_flush(self.cx) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
}

/// 包装 `rustls::ClientConnection` 的异步 TLS 客户端流。
pub(crate) struct RustlsClientStream<S> {
    io: S,
    conn: ClientConnection,
    eof: bool,
    need_flush: bool,
    write_shutdown: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> RustlsClientStream<S> {
    pub(crate) async fn connect(
        io: S,
        config: Arc<rustls::ClientConfig>,
        host: &str,
    ) -> io::Result<Self> {
        let server_name = ServerName::try_from(host.to_owned())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "无效的 TLS 主机名"))?;
        let conn = ClientConnection::new(config, server_name)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let mut stream = Self {
            io,
            conn,
            eof: false,
            need_flush: false,
            write_shutdown: false,
        };
        poll_fn(|cx| stream.poll_handshake(cx)).await?;
        Ok(stream)
    }

    fn read_tls_io(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let mut adapter = SyncReadAdapter {
            io: &mut self.io,
            cx,
        };
        let n = match self.conn.read_tls(&mut adapter) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
            Err(err) => return Poll::Ready(Err(err)),
        };
        if let Err(err) = self.conn.process_new_packets() {
            let _ = self.write_tls_io(cx);
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
        }
        Poll::Ready(Ok(n))
    }

    fn write_tls_io(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let mut adapter = SyncWriteAdapter {
            io: &mut self.io,
            cx,
        };
        match self.conn.write_tls(&mut adapter) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            other => Poll::Ready(other),
        }
    }

    fn drain_write(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.conn.wants_write() {
            match self.write_tls_io(cx) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(_)) => self.need_flush = true,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            let mut write_blocked = false;
            let mut read_blocked = false;

            match self.drain_write(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => write_blocked = true,
            }
            if self.need_flush {
                match Pin::new(&mut self.io).poll_flush(cx) {
                    Poll::Ready(Ok(())) => self.need_flush = false,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Pending => write_blocked = true,
                }
            }
            while !self.eof && self.conn.wants_read() {
                match self.read_tls_io(cx) {
                    Poll::Ready(Ok(0)) => {
                        self.eof = true;
                        break;
                    }
                    Poll::Ready(Ok(_)) => {}
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Pending => {
                        read_blocked = true;
                        break;
                    }
                }
            }
            if !self.conn.is_handshaking() && !self.conn.wants_write() && !self.need_flush {
                return Poll::Ready(Ok(()));
            }
            if self.eof && self.conn.is_handshaking() {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            if write_blocked && (read_blocked || self.eof || !self.conn.wants_read()) {
                return Poll::Pending;
            }
            if read_blocked && !self.conn.wants_write() {
                return Poll::Pending;
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsClientStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            match this.conn.reader().read(buf.initialize_unfilled()) {
                Ok(0) => return Poll::Ready(Ok(())),
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
            if this.eof {
                // RFC 8446 §6.1：未收到对端 TLS close_notify 即遭遇底层 TCP EOF，视为截断错误而非优雅关闭。
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TLS 连接未收到 close_notify 即被截断",
                )));
            }
            match this.read_tls_io(cx) {
                Poll::Ready(Ok(0)) => {
                    this.eof = true;
                }
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RustlsClientStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.write_shutdown {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TLS 写端已关闭",
            )));
        }
        // 已有未写出密文时先推进刷出并把 Pending 作为真实背压向上传播，避免慢链路无界堆放大。
        if this.conn.wants_write() {
            match this.drain_write(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = this.conn.writer().write(buf)?;
        if n > 0 {
            this.need_flush = true;
        }
        match this.drain_write(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Pending => {}
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match this.drain_write(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Pending => return Poll::Pending,
        }
        match Pin::new(&mut this.io).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                this.need_flush = false;
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if !this.write_shutdown {
            this.conn.send_close_notify();
            this.write_shutdown = true;
        }
        match this.drain_write(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Pending => return Poll::Pending,
        }
        if this.need_flush {
            match Pin::new(&mut this.io).poll_flush(cx) {
                Poll::Ready(Ok(())) => this.need_flush = false,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Waker};

    use super::*;

    struct PendingWriteStream {
        read_pending: bool,
    }

    impl AsyncRead for PendingWriteStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.read_pending {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }

    impl AsyncWrite for PendingWriteStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    #[test]
    fn poll_handshake_and_poll_write_propagate_pending_without_spinning() {
        let cfg = crate::ws::default_tls_client_config().expect("tls cfg");
        let name = ServerName::try_from("example.com".to_owned()).expect("name");
        let conn = ClientConnection::new(cfg, name).expect("conn");
        assert!(conn.wants_write() && !conn.wants_read());

        let mut stream = RustlsClientStream {
            io: PendingWriteStream { read_pending: true },
            conn,
            eof: false,
            need_flush: false,
            write_shutdown: false,
        };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // 1. 握手期间 wants_write && !wants_read 且底层写阻塞，必须立即返回 Pending 而非死循环。
        assert!(matches!(stream.poll_handshake(&mut cx), Poll::Pending));

        // 2. poll_write 在已有待写出密文时必须先 drain 并向上传播 Pending 背压，不得继续囤积明文。
        assert!(matches!(
            Pin::new(&mut stream).poll_write(&mut cx, b"payload"),
            Poll::Pending
        ));
    }

    #[test]
    fn poll_read_never_polls_inner_write_or_steals_write_waker() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingWriteStream {
            write_polls: Arc<AtomicUsize>,
        }
        impl AsyncRead for CountingWriteStream {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }
        impl AsyncWrite for CountingWriteStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                self.write_polls.fetch_add(1, Ordering::SeqCst);
                Poll::Pending
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Pending
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }

        let cfg = crate::ws::default_tls_client_config().expect("tls cfg");
        let name = ServerName::try_from("example.com".to_owned()).expect("name");
        let conn = ClientConnection::new(cfg, name).expect("conn");
        assert!(conn.wants_write());
        let write_polls = Arc::new(AtomicUsize::new(0));
        let mut stream = RustlsClientStream {
            io: CountingWriteStream {
                write_polls: write_polls.clone(),
            },
            conn,
            eof: false,
            need_flush: true,
            write_shutdown: false,
        };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // 写端因发送缓冲满挂起并登记写 Waker。
        assert!(matches!(
            Pin::new(&mut stream).poll_flush(&mut cx),
            Poll::Pending
        ));
        let polls_after_flush = write_polls.load(Ordering::SeqCst);
        assert!(polls_after_flush > 0);

        // 拆分任务下读端轮询 poll_read 不得碰底层 poll_write，避免覆盖写任务 Waker 导致写超时。
        let mut raw = [0u8; 16];
        let mut buf = ReadBuf::new(&mut raw);
        assert!(matches!(
            Pin::new(&mut stream).poll_read(&mut cx, &mut buf),
            Poll::Pending
        ));
        assert_eq!(write_polls.load(Ordering::SeqCst), polls_after_flush);
    }

    async fn connect_tls_pair() -> (
        RustlsClientStream<tokio::net::TcpStream>,
        tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    ) {
        use rustls::pki_types::PrivateKeyDer;
        use tokio::net::{TcpListener, TcpStream};
        use tokio_rustls::TlsAcceptor;

        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("generate self-signed cert");
        let cert_der = certified.cert.der().to_vec();
        let key_der = PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into());
        let server_cfg = rustls::ServerConfig::builder_with_provider(crate::ws::tls_provider())
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key_der)
            .expect("server cfg");
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let client_cfg = crate::ws::build_tls_client_config(&[cert_der]).expect("client cfg");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accept = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            acceptor.accept(tcp).await.expect("tls accept")
        });
        let tcp = TcpStream::connect(addr).await.expect("connect");
        let client = RustlsClientStream::connect(tcp, client_cfg, "localhost")
            .await
            .expect("client connect");
        let server = accept.await.expect("join accept");
        (client, server)
    }

    #[tokio::test]
    async fn poll_read_returns_ok_eof_after_close_notify() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, mut server) = connect_tls_pair().await;
        server.write_all(b"hello").await.expect("write");
        server.shutdown().await.expect("send close_notify");
        drop(server);

        let mut buf = [0u8; 16];
        let n = client.read(&mut buf).await.expect("read data");
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(client.read(&mut buf).await.expect("clean eof"), 0);
        assert_eq!(client.read(&mut buf).await.expect("repeated eof"), 0);
    }

    #[tokio::test]
    async fn poll_read_returns_unexpected_eof_on_tcp_truncation_without_close_notify() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, mut server) = connect_tls_pair().await;
        server.write_all(b"hello").await.expect("write");
        server.flush().await.expect("flush");
        let (tcp, _conn) = server.into_inner();
        drop(tcp);

        let mut buf = [0u8; 16];
        let n = client.read(&mut buf).await.expect("read data");
        assert_eq!(&buf[..n], b"hello");
        let err = client
            .read(&mut buf)
            .await
            .expect_err("无 close_notify 的 TCP 截断必须返回 UnexpectedEof");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
