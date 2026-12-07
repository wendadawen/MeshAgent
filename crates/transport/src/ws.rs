//! 通用全双工 WebSocket 通道，供局域网直连与 WSS 中继共用。
//!
//! 读写拆开后各自加锁，收发互不阻塞。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::traits::{Channel, TransportError};

/// 单帧最大字节数（覆盖 32 MiB 明文与 Noise 分片开销，防默认 64 MiB 内存放大）。
const MAX_WS_MESSAGE_BYTES: usize = 36 * 1024 * 1024;
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg.max_frame_size = Some(MAX_WS_MESSAGE_BYTES);
    cfg
}

pub(crate) type ClientSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(crate) type ServerSocket = WebSocketStream<TcpStream>;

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

    async fn flush(&mut self) -> Result<(), WsError> {
        match self {
            Self::Client(sink) => sink.flush().await,
            Self::Server(sink) => sink.flush().await,
        }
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
    closed: AtomicBool,
}

impl WsChannel {
    pub(crate) fn from_client(socket: ClientSocket, peer: String) -> Self {
        let (sink, stream) = futures_util::StreamExt::split(socket);
        Self::from_halves(WsWriter::Client(sink), WsReader::Client(stream), peer)
    }

    pub(crate) fn from_server(socket: ServerSocket, peer: String) -> Self {
        let (sink, stream) = futures_util::StreamExt::split(socket);
        Self::from_halves(WsWriter::Server(sink), WsReader::Server(stream), peer)
    }

    fn from_halves(writer: WsWriter, reader: WsReader, peer: String) -> Self {
        Self {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
            peer,
            closed: AtomicBool::new(false),
        }
    }

    fn encode(payload: Vec<u8>) -> Message {
        match String::from_utf8(payload) {
            Ok(text) => Message::text(text),
            Err(err) => Message::binary(err.into_bytes()),
        }
    }
}

#[async_trait]
impl Channel for WsChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let message = Self::encode(payload);
        let mut writer = tokio::time::timeout(WS_WRITE_TIMEOUT, self.writer.lock())
            .await
            .map_err(|_| TransportError::Io("等待 WebSocket 写锁超时".into()))?;
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        tokio::time::timeout(WS_WRITE_TIMEOUT, writer.send(message))
            .await
            .map_err(|_| {
                self.closed.store(true, Ordering::Release);
                TransportError::Io("WebSocket 发送超时".into())
            })?
            .map_err(map_ws)
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let mut reader = self.reader.lock().await;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            match reader.next().await {
                None => return Ok(None),
                Some(Err(WsError::ConnectionClosed)) => return Ok(None),
                Some(Err(err)) => return Err(map_ws(err)),
                Some(Ok(Message::Ping(_))) => {
                    // 库已把 Pong 放进写缓冲，限时刷出，避免慢消费者卡死读循环。
                    if let Ok(mut writer) =
                        tokio::time::timeout(WS_CLOSE_TIMEOUT, self.writer.lock()).await
                    {
                        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, writer.flush()).await;
                    }
                }
                Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Ok(Message::Text(text))) => return Ok(Some(text.as_bytes().to_vec())),
                Some(Ok(Message::Binary(bytes))) => return Ok(Some(bytes.to_vec())),
            }
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::AcqRel) {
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
}

fn map_ws(err: WsError) -> TransportError {
    match err {
        WsError::ConnectionClosed | WsError::AlreadyClosed => TransportError::Closed,
        other => TransportError::Io(other.to_string()),
    }
}
