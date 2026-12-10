//! 中继双向 WebSocket 桥接与 64 KiB 标准 RFC 6455 分片转发。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tracing::debug;

use crate::guard::{LimitedStream, PrefixedStream};

pub(crate) const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
pub(crate) const RELAY_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) type WsStream = WebSocketStream<PrefixedStream<LimitedStream<TcpStream>>>;

pub(crate) async fn close_quietly(ws: &mut WsStream) {
    let _ = tokio::time::timeout(RELAY_CLOSE_TIMEOUT, ws.close(None)).await;
}

pub(crate) async fn pipe_bidirectional(link_ws: WsStream, hub_ws: WsStream) {
    let (mut link_tx, mut link_rx) = link_ws.split();
    let (mut hub_tx, mut hub_rx) = hub_ws.split();

    loop {
        tokio::select! {
            item = link_rx.next() => match item {
                Some(Ok(msg)) => {
                    if forward_msg(&mut hub_tx, msg).await.is_err() {
                        break;
                    }
                }
                _ => break,
            },
            item = hub_rx.next() => match item {
                Some(Ok(msg)) => {
                    if forward_msg(&mut link_tx, msg).await.is_err() {
                        break;
                    }
                }
                _ => break,
            },
            _ = tokio::time::sleep(BRIDGE_IDLE_TIMEOUT) => {
                debug!("中继桥接空闲超时，已自动关闭");
                break;
            }
        }
    }
    let _ = tokio::time::timeout(RELAY_CLOSE_TIMEOUT, hub_tx.close()).await;
    let _ = tokio::time::timeout(RELAY_CLOSE_TIMEOUT, link_tx.close()).await;
}

/// 按 64 KiB 标准 RFC 6455 分片转发大二进制/文本消息，与收端 `max_frame_size = 64 KiB` 严格对齐。
async fn forward_fragmented<S, E>(sink: &mut S, bytes: Bytes, first: Data) -> Result<(), ()>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    let fut = async {
        let total = bytes.len();
        let mut offset = 0usize;
        while offset < total {
            let end = (offset + MAX_WS_FRAME_BYTES).min(total);
            let opcode = if offset == 0 {
                OpCode::Data(first)
            } else {
                OpCode::Data(Data::Continue)
            };
            let frame = Frame::message(bytes.slice(offset..end), opcode, end == total);
            sink.feed(Message::Frame(frame)).await.map_err(|_| ())?;
            offset = end;
        }
        sink.flush().await.map_err(|_| ())
    };
    tokio::time::timeout(RELAY_WRITE_TIMEOUT, fut)
        .await
        .map_err(|_| ())?
}

pub(crate) async fn forward_msg<S, E>(sink: &mut S, msg: Message) -> Result<(), ()>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    match msg {
        Message::Binary(bytes) if bytes.len() > MAX_WS_FRAME_BYTES => {
            forward_fragmented(sink, bytes, Data::Binary).await
        }
        Message::Text(text) if text.len() > MAX_WS_FRAME_BYTES => {
            forward_fragmented(sink, text.into(), Data::Text).await
        }
        Message::Binary(_) | Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {
            match tokio::time::timeout(RELAY_WRITE_TIMEOUT, sink.send(msg)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) | Err(_) => Err(()),
            }
        }
        Message::Close(_) => Err(()),
        Message::Frame(_) => Ok(()),
    }
}
