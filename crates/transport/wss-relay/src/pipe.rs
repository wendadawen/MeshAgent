//! 中继双向 WebSocket 桥接与 64 KiB 标准 RFC 6455 分片转发。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::send_fragmented;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::guard::{LimitedStream, PrefixedStream};

const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) type WsStream = WebSocketStream<PrefixedStream<LimitedStream<TcpStream>>>;

pub(crate) async fn close_ws(
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    side: &str,
) {
    match timeout(RELAY_CLOSE_TIMEOUT, writer.close()).await {
        Ok(Ok(())) | Ok(Err(WsError::AlreadyClosed | WsError::ConnectionClosed)) => {}
        Ok(Err(err)) => debug!(side, error = %err, "中继关闭写端失败"),
        Err(_) => debug!(side, "中继关闭写端超时"),
    }
}

pub(crate) async fn pipe_bidirectional<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
) {
    let (mut link_tx, link_rx) = link_ws.split();
    let (mut hub_tx, hub_rx) = hub_ws.split();
    // 早到帧也走同一个泵，保序且不阻塞反向流量。
    let link_rx = stream::iter(early.into_iter().map(Ok)).chain(link_rx);
    let activity = Notify::new();
    let idle = async {
        while timeout(BRIDGE_IDLE_TIMEOUT, activity.notified())
            .await
            .is_ok()
        {}
    };
    tokio::select! {
        _ = pump(link_rx, &mut hub_tx, "link→hub", &activity) => {}
        _ = pump(hub_rx, &mut link_tx, "hub→link", &activity) => {}
        _ = idle => debug!("中继桥接双向空闲超时"),
    }
    tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
}

async fn pump(
    mut reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    direction: &str,
    activity: &Notify,
) {
    while let Some(item) = reader.next().await {
        let msg = match item {
            Ok(msg) => msg,
            Err(err) => {
                debug!(direction, error = %err, "中继读取失败");
                return;
            }
        };
        activity.notify_one();
        let bytes = msg.len();
        let (payload, opcode) = match msg {
            Message::Binary(data) => (data, Data::Binary),
            Message::Text(data) => (data.into(), Data::Text),
            Message::Close(frame) => {
                debug!(direction, bytes, code = ?frame.map(|f| f.code), "中继收到对端关闭帧");
                return;
            }
            // Ping/Pong 只属于当前这条连接，继续读取会驱动协议栈刷出自动回执。
            _ => continue,
        };
        if let Err(err) = send_fragmented(writer, payload, opcode).await {
            warn!(direction, bytes, error = %err, "中继转发失败");
            return;
        }
    }
    debug!(direction, "中继对端已断开");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};
    use tokio_tungstenite::tungstenite::protocol::Role;

    async fn pair() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (client, relay) = duplex(1024);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(relay, Role::Server, None).await,
        )
    }

    #[tokio::test]
    async fn blocked_writer_does_not_block_reverse_traffic_or_forward_ping() {
        let (mut link, left) = pair().await;
        let (mut hub, right) = pair().await;
        let bridge = tokio::spawn(pipe_bidirectional(left, right, Vec::new()));
        timeout(Duration::from_secs(2), async {
            link.send(Message::Ping(vec![1].into()))
                .await
                .expect("探活");
            assert_eq!(
                link.next().await.transpose().expect("回复"),
                Some(Message::Pong(vec![1].into()))
            );
            // 数据大于内存管道；Hub 暂时不读，确保 link→hub 写入尚未完成。
            let large = Message::binary(vec![7; 8192]);
            link.send(large.clone()).await.expect("大消息");
            hub.send(Message::text("反向消息")).await.expect("反向发送");
            assert_eq!(
                link.next().await.transpose().expect("反向接收"),
                Some(Message::text("反向消息"))
            );
            assert_eq!(hub.next().await.transpose().expect("正向接收"), Some(large));
            link.close(None).await.expect("关闭");
            bridge.await.expect("桥接退出");
        })
        .await
        .expect("反向通信被慢写阻塞");
    }
}
