//! 中继双向 WebSocket 桥接、双向 Ping 探活与 64 KiB 标准 RFC 6455 分片转发。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::{WS_WRITE_TIMEOUT, send_fragmented};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::guard::{LimitedStream, PrefixedStream};

const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// 桥接数据通道单侧静默探活周期：对端超过该时长无任何入站帧时主动发送 WebSocket Ping。
const BRIDGE_PING_INTERVAL: Duration = Duration::from_secs(12);
/// 连续错失 2 次 Ping 回执（第 3 轮静默，约 24–36 秒）即判定死桥并立即关闭，杜绝僵尸桥倒灌。
const BRIDGE_MAX_MISSED_PONGS: u8 = 2;

#[derive(Clone, Copy)]
struct BridgeTiming {
    idle_timeout: Duration,
    ping_interval: Duration,
    max_missed_pongs: u8,
}

impl Default for BridgeTiming {
    fn default() -> Self {
        Self {
            idle_timeout: BRIDGE_IDLE_TIMEOUT,
            ping_interval: BRIDGE_PING_INTERVAL,
            max_missed_pongs: BRIDGE_MAX_MISSED_PONGS,
        }
    }
}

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
    pipe_bidirectional_with_timing(link_ws, hub_ws, early, BridgeTiming::default()).await;
}

async fn pipe_bidirectional_with_timing<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    timing: BridgeTiming,
) {
    let (mut link_tx, link_rx) = link_ws.split();
    let (mut hub_tx, hub_rx) = hub_ws.split();
    // 早到帧也走同一个泵，保序且不阻塞反向流量。
    let link_rx = stream::iter(early.into_iter().map(Ok)).chain(link_rx);
    let activity = Notify::new();
    let link_seen = AtomicBool::new(false);
    let hub_seen = AtomicBool::new(false);
    let idle = async {
        while timeout(timing.idle_timeout, activity.notified())
            .await
            .is_ok()
        {}
    };
    tokio::select! {
        _ = pump(link_rx, &mut hub_tx, "link→hub", &activity, &link_seen, &hub_seen, timing) => {}
        _ = pump(hub_rx, &mut link_tx, "hub→link", &activity, &hub_seen, &link_seen, timing) => {}
        _ = idle => debug!("中继桥接双向空闲超时"),
    }
    tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
}

async fn pump(
    mut reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    direction: &str,
    activity: &Notify,
    src_seen: &AtomicBool,
    dst_seen: &AtomicBool,
    timing: BridgeTiming,
) {
    let mut ticker = interval_at(Instant::now() + timing.ping_interval, timing.ping_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;

    loop {
        // 探活优先于单向洪泛：即便源端持续推流，对端静默失活也能按期触发 Ping 并及时收尾。
        let item = tokio::select! {
            biased;
            _ = ticker.tick() => {
                if dst_seen.swap(false, Ordering::AcqRel) {
                    missed_pongs = 0;
                    continue;
                }
                if missed_pongs >= timing.max_missed_pongs {
                    warn!(direction, missed_pongs, "中继桥接对端连续失活，强制关闭死桥");
                    return;
                }
                match timeout(WS_WRITE_TIMEOUT, writer.send(Message::Ping(Vec::new().into()))).await {
                    Ok(Ok(())) => {
                        missed_pongs = missed_pongs.saturating_add(1);
                        continue;
                    }
                    Ok(Err(err)) => {
                        warn!(direction, error = %err, "中继桥接发送探活 Ping 失败");
                        return;
                    }
                    Err(_) => {
                        warn!(direction, "中继桥接发送探活 Ping 超时");
                        return;
                    }
                }
            }
            item = reader.next() => item,
        };
        let Some(item) = item else {
            break;
        };
        let msg = match item {
            Ok(msg) => msg,
            Err(err) => {
                debug!(direction, error = %err, "中继读取失败");
                return;
            }
        };
        src_seen.store(true, Ordering::Release);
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

    #[tokio::test]
    async fn dead_link_under_one_way_hub_flood_is_reaped_by_ping_probe() {
        use tokio::io::AsyncReadExt;

        let (mut link_raw, left_raw) = duplex(1024);
        let left = WebSocketStream::from_raw_socket(left_raw, Role::Server, None).await;
        let (mut hub, right) = pair().await;
        let timing = BridgeTiming {
            idle_timeout: Duration::from_secs(60),
            ping_interval: Duration::from_millis(25),
            max_missed_pongs: 2,
        };
        let bridge = tokio::spawn(pipe_bidirectional_with_timing(
            left,
            right,
            Vec::new(),
            timing,
        ));
        // 模拟网络黑洞 Link：底层套接字吃进字节（如反代缓冲），但绝不回发任何 Pong 或上行帧。
        let blackhole = tokio::spawn(async move {
            let mut total = 0usize;
            let mut buf = [0u8; 512];
            while let Ok(n) = link_raw.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        });
        // Hub 持续单向发流，验证单向活动无法掩盖 Link 失活。
        let flood = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            while hub.send(Message::text("持续事件")).await.is_ok() {
                tick.tick().await;
            }
        });
        timeout(Duration::from_secs(2), bridge)
            .await
            .expect("单向推流下死桥未按期关闭")
            .expect("桥接任务退出");
        let received = timeout(Duration::from_secs(1), blackhole)
            .await
            .expect("黑洞端未收到关闭")
            .expect("黑洞任务退出");
        assert!(received > 0, "黑洞端应已接收到转发帧与探活 Ping");
        flood.abort();
    }

    #[tokio::test]
    async fn responsive_peers_stay_alive_across_multiple_ping_cycles() {
        let (link, left) = pair().await;
        let (hub, right) = pair().await;
        let timing = BridgeTiming {
            idle_timeout: Duration::from_secs(60),
            ping_interval: Duration::from_millis(25),
            max_missed_pongs: 1,
        };
        let bridge = tokio::spawn(pipe_bidirectional_with_timing(
            left,
            right,
            Vec::new(),
            timing,
        ));
        let respond = |mut ws: WebSocketStream<DuplexStream>| async move {
            let mut pongs = 0usize;
            while pongs < 3 {
                match ws.next().await {
                    Some(Ok(Message::Ping(data))) => {
                        ws.send(Message::Pong(data)).await.expect("回 Pong");
                        pongs += 1;
                    }
                    Some(Ok(_)) => {}
                    other => panic!("健康对端意外中断: {other:?}"),
                }
            }
            ws
        };
        let (mut link, mut hub) = timeout(Duration::from_secs(2), async {
            tokio::join!(respond(link), respond(hub))
        })
        .await
        .expect("两端响应探活超时");
        link.send(Message::text("仍在线")).await.expect("发送");
        loop {
            match timeout(Duration::from_secs(1), hub.next())
                .await
                .expect("等待转发超时")
            {
                Some(Ok(Message::Ping(data))) => hub.send(Message::Pong(data)).await.expect("Pong"),
                Some(Ok(Message::Text(text))) => {
                    assert_eq!(text, "仍在线");
                    break;
                }
                other => panic!("期望收到文本帧，实际: {other:?}"),
            }
        }
        link.close(None).await.expect("关闭");
        timeout(Duration::from_secs(1), bridge)
            .await
            .expect("桥接未退出")
            .expect("桥接任务");
    }
}
