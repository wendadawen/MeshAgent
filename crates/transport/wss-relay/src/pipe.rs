//! 中继双向 WebSocket 桥接、双向 Ping 探活与 64 KiB 标准 RFC 6455 分片转发。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
const BRIDGE_PING_INTERVAL: Duration = Duration::from_secs(20);
/// 连续错失 3 次 Ping 回执（第 4 轮静默，约 60–80 秒，与 `/hub` 控制通道一致）即判定死桥并回收，
/// 避免移动端短时息屏/切网/弱网抖动被 24–36 秒过早误杀。
const BRIDGE_MAX_MISSED_PONGS: u8 = 3;

/// 单次桥接结束摘要（仅含脱敏计数与原因，供可观测日志定位断连根因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BridgeEnd {
    pub reason: &'static str,
    pub to_link: u64,
    pub to_hub: u64,
}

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
) -> BridgeEnd {
    pipe_bidirectional_with_timing(link_ws, hub_ws, early, BridgeTiming::default()).await
}

async fn pipe_bidirectional_with_timing<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    timing: BridgeTiming,
) -> BridgeEnd {
    let (mut link_tx, link_rx) = link_ws.split();
    let (mut hub_tx, hub_rx) = hub_ws.split();
    // 早到帧也走同一个泵，保序且不阻塞反向流量。
    let link_rx = stream::iter(early.into_iter().map(Ok)).chain(link_rx);
    let activity = Notify::new();
    let link_seen = AtomicBool::new(false);
    let hub_seen = AtomicBool::new(false);
    let to_hub = AtomicU64::new(0);
    let to_link = AtomicU64::new(0);
    let idle = async {
        while timeout(timing.idle_timeout, activity.notified())
            .await
            .is_ok()
        {}
    };
    let to_hub_ctx = PumpContext {
        direction: "link→hub",
        activity: &activity,
        src_seen: &link_seen,
        dst_seen: &hub_seen,
        forwarded_bytes: &to_hub,
        timing,
    };
    let to_link_ctx = PumpContext {
        direction: "hub→link",
        activity: &activity,
        src_seen: &hub_seen,
        dst_seen: &link_seen,
        forwarded_bytes: &to_link,
        timing,
    };
    let reason = tokio::select! {
        r = pump(link_rx, &mut hub_tx, to_hub_ctx) => r,
        r = pump(hub_rx, &mut link_tx, to_link_ctx) => r,
        _ = idle => {
            debug!("中继桥接双向空闲超时");
            "idle_timeout"
        }
    };
    tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
    BridgeEnd {
        reason,
        to_link: to_link.load(Ordering::Relaxed),
        to_hub: to_hub.load(Ordering::Relaxed),
    }
}

struct PumpContext<'a> {
    direction: &'static str,
    activity: &'a Notify,
    src_seen: &'a AtomicBool,
    dst_seen: &'a AtomicBool,
    forwarded_bytes: &'a AtomicU64,
    timing: BridgeTiming,
}

async fn pump(
    mut reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: PumpContext<'_>,
) -> &'static str {
    let mut ticker = interval_at(
        Instant::now() + ctx.timing.ping_interval,
        ctx.timing.ping_interval,
    );
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;
    let direction = ctx.direction;
    let to_link = direction == "hub→link";

    loop {
        // 探活优先于单向洪泛：即便源端持续推流，对端静默失活也能按期触发 Ping 并及时收尾。
        let item = tokio::select! {
            biased;
            _ = ticker.tick() => {
                if ctx.dst_seen.swap(false, Ordering::AcqRel) {
                    missed_pongs = 0;
                    continue;
                }
                if missed_pongs >= ctx.timing.max_missed_pongs {
                    warn!(direction, missed_pongs, "中继桥接对端连续失活，强制关闭死桥");
                    return if to_link { "link_ping_timeout" } else { "hub_ping_timeout" };
                }
                match timeout(WS_WRITE_TIMEOUT, writer.send(Message::Ping(Vec::new().into()))).await {
                    Ok(Ok(())) => {
                        missed_pongs = missed_pongs.saturating_add(1);
                        continue;
                    }
                    Ok(Err(err)) => {
                        warn!(direction, error = %err, "中继桥接发送探活 Ping 失败");
                        return if to_link { "link_ping_error" } else { "hub_ping_error" };
                    }
                    Err(_) => {
                        warn!(direction, "中继桥接发送探活 Ping 超时");
                        return if to_link { "link_ping_write_timeout" } else { "hub_ping_write_timeout" };
                    }
                }
            }
            item = reader.next() => item,
        };
        let Some(item) = item else {
            debug!(direction, "中继对端已断开");
            return if to_link { "hub_eof" } else { "link_eof" };
        };
        let msg = match item {
            Ok(msg) => msg,
            Err(err) => {
                debug!(direction, error = %err, "中继读取失败");
                return if to_link {
                    "hub_read_error"
                } else {
                    "link_read_error"
                };
            }
        };
        ctx.src_seen.store(true, Ordering::Release);
        ctx.activity.notify_one();
        let bytes = msg.len();
        let (payload, opcode) = match msg {
            Message::Binary(data) => (data, Data::Binary),
            Message::Text(data) => (data.into(), Data::Text),
            Message::Close(frame) => {
                debug!(direction, bytes, code = ?frame.map(|f| f.code), "中继收到对端关闭帧");
                return if to_link { "hub_close" } else { "link_close" };
            }
            // Ping/Pong 只属于当前这条连接，继续读取会驱动协议栈刷出自动回执。
            _ => continue,
        };
        if let Err(err) = send_fragmented(writer, payload, opcode).await {
            warn!(direction, bytes, error = %err, "中继转发失败");
            return if to_link {
                "link_write_error"
            } else {
                "hub_write_error"
            };
        }
        ctx.forwarded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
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
        let end = timeout(Duration::from_secs(2), bridge)
            .await
            .expect("单向推流下死桥未按期关闭")
            .expect("桥接任务退出");
        assert_eq!(end.reason, "link_ping_timeout");
        assert!(end.to_link > 0);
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
        let end = timeout(Duration::from_secs(1), bridge)
            .await
            .expect("桥接未退出")
            .expect("桥接任务");
        assert_eq!(end.reason, "link_close");
        assert!(end.to_hub > 0);
    }

    #[test]
    fn default_bridge_timing_matches_mobile_friendly_tolerance() {
        let timing = BridgeTiming::default();
        assert_eq!(timing.ping_interval, Duration::from_secs(20));
        assert_eq!(timing.max_missed_pongs, 3);
    }
}
