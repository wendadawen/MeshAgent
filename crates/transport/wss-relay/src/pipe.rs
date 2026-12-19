//! 中继双向 WebSocket 桥接、双向 Ping 探活与 64 KiB 标准 RFC 6455 分片直写转发。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::{WS_WRITE_TIMEOUT, send_fragmented};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::guard::{LimitedStream, PrefixedStream};

const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// 桥接数据通道单侧静默探活周期：对端超过该时长无任何入站帧时主动发送 WebSocket Ping。
const BRIDGE_PING_INTERVAL: Duration = Duration::from_secs(20);
/// 连续错失 3 次 Ping 回执（第 4 轮静默，约 60–80 秒，与 `/hub` 控制通道一致）即判定死桥并回收，
/// 避免移动端短时息屏/切网/弱网抖动被过早误杀。
const BRIDGE_MAX_MISSED_PONGS: u8 = 3;

struct PauseGuard<'a>(&'a AtomicBool);

impl<'a> PauseGuard<'a> {
    fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 单次桥接结束摘要（仅含脱敏计数与原因，供可观测日志定位断连根因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BridgeEnd {
    pub reason: &'static str,
    pub to_link: u64,
    pub to_hub: u64,
}

#[derive(Clone)]
struct BridgeTiming {
    ping_interval: Duration,
    max_missed_pongs: u8,
    #[cfg(test)]
    paused_tick_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl Default for BridgeTiming {
    fn default() -> Self {
        Self {
            ping_interval: BRIDGE_PING_INTERVAL,
            max_missed_pongs: BRIDGE_MAX_MISSED_PONGS,
            #[cfg(test)]
            paused_tick_tx: None,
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
    let link_seen = AtomicBool::new(false);
    let hub_seen = AtomicBool::new(false);
    let link_read_paused = AtomicBool::new(false);
    let hub_read_paused = AtomicBool::new(false);
    let to_hub = AtomicU64::new(0);
    let to_link = AtomicU64::new(0);
    let to_hub_ctx = PumpContext {
        direction: "link→hub",
        src_seen: &link_seen,
        dst_seen: &hub_seen,
        src_read_paused: &link_read_paused,
        dst_read_paused: &hub_read_paused,
        forwarded_bytes: &to_hub,
        timing: timing.clone(),
    };
    let to_link_ctx = PumpContext {
        direction: "hub→link",
        src_seen: &hub_seen,
        dst_seen: &link_seen,
        src_read_paused: &hub_read_paused,
        dst_read_paused: &link_read_paused,
        forwarded_bytes: &to_link,
        timing,
    };
    let reason = tokio::select! {
        r = pump(link_rx, &mut hub_tx, to_hub_ctx) => r,
        r = pump(hub_rx, &mut link_tx, to_link_ctx) => r,
    };
    if is_graceful_read_end(reason) {
        tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
    }
    BridgeEnd {
        reason,
        to_link: to_link.load(Ordering::Relaxed),
        to_hub: to_hub.load(Ordering::Relaxed),
    }
}

struct PumpContext<'a> {
    direction: &'static str,
    src_seen: &'a AtomicBool,
    dst_seen: &'a AtomicBool,
    src_read_paused: &'a AtomicBool,
    dst_read_paused: &'a AtomicBool,
    forwarded_bytes: &'a AtomicU64,
    timing: BridgeTiming,
}

enum Incoming {
    Data(Bytes, Data),
    Control,
    End(&'static str),
}

fn is_graceful_read_end(reason: &str) -> bool {
    matches!(reason, "hub_close" | "link_close" | "hub_eof" | "link_eof")
}

fn classify_incoming(
    item: Option<Result<Message, WsError>>,
    direction: &'static str,
    src_seen: &AtomicBool,
) -> Incoming {
    let to_link = direction == "hub→link";
    let Some(item) = item else {
        debug!(direction, "中继对端已断开");
        return Incoming::End(if to_link { "hub_eof" } else { "link_eof" });
    };
    let msg = match item {
        Ok(msg) => msg,
        Err(err) => {
            debug!(direction, error = %err, "中继读取失败");
            return Incoming::End(if to_link {
                "hub_read_error"
            } else {
                "link_read_error"
            });
        }
    };
    src_seen.store(true, Ordering::Release);
    match msg {
        Message::Binary(data) => Incoming::Data(data, Data::Binary),
        Message::Text(data) => Incoming::Data(data.into(), Data::Text),
        Message::Close(frame) => {
            debug!(direction, code = ?frame.map(|f| f.code), "中继收到对端关闭帧");
            Incoming::End(if to_link { "hub_close" } else { "link_close" })
        }
        // Ping/Pong 只属于当前这条连接，继续读取会驱动协议栈刷出自动回执。
        _ => Incoming::Control,
    }
}

async fn on_ping_tick(
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: &PumpContext<'_>,
    missed_pongs: &mut u8,
) -> Option<&'static str> {
    let direction = ctx.direction;
    let to_link = direction == "hub→link";
    if ctx.dst_seen.swap(false, Ordering::AcqRel) {
        *missed_pongs = 0;
        return None;
    }
    if ctx.dst_read_paused.load(Ordering::Acquire) {
        // 目标端正受本侧慢接收背压暂停读取，不能将对端误判为 Ping 失活。
        *missed_pongs = 0;
        #[cfg(test)]
        if let Some(notify_tx) = &ctx.timing.paused_tick_tx {
            let _ = notify_tx.send(());
        }
        return None;
    }
    if *missed_pongs >= ctx.timing.max_missed_pongs {
        warn!(
            direction,
            missed_pongs = *missed_pongs,
            "中继桥接对端连续失活，强制关闭死桥"
        );
        return Some(if to_link {
            "link_ping_timeout"
        } else {
            "hub_ping_timeout"
        });
    }
    match timeout(
        WS_WRITE_TIMEOUT,
        writer.send(Message::Ping(Vec::new().into())),
    )
    .await
    {
        Ok(Ok(())) => {
            *missed_pongs = missed_pongs.saturating_add(1);
            None
        }
        Ok(Err(err)) => {
            warn!(direction, error = %err, "中继桥接发送探活 Ping 失败");
            Some(if to_link {
                "link_ping_error"
            } else {
                "hub_ping_error"
            })
        }
        Err(_) => {
            warn!(direction, "中继桥接发送探活 Ping 超时");
            Some(if to_link {
                "link_ping_write_timeout"
            } else {
                "hub_ping_write_timeout"
            })
        }
    }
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
    let mut pending: Option<(Bytes, Data)> = None;
    let direction = ctx.direction;
    let to_link = direction == "hub→link";

    loop {
        // 探活优先于单向洪泛：即便源端持续推流或已有待发消息，对端静默失活也能按期触发 Ping 并及时收尾。
        let next_msg = if pending.is_some() {
            tokio::select! {
                biased;
                _ = ticker.tick() => {
                    if let Some(reason) = on_ping_tick(writer, &ctx, &mut missed_pongs).await {
                        return reason;
                    }
                    continue;
                }
                () = std::future::ready(()) => pending.take(),
            }
        } else {
            tokio::select! {
                biased;
                _ = ticker.tick() => {
                    if let Some(reason) = on_ping_tick(writer, &ctx, &mut missed_pongs).await {
                        return reason;
                    }
                    continue;
                }
                item = reader.next() => match classify_incoming(item, direction, ctx.src_seen) {
                    Incoming::Data(payload, opcode) => Some((payload, opcode)),
                    Incoming::Control => continue,
                    Incoming::End(reason) => return reason,
                }
            }
        };
        let Some((payload, opcode)) = next_msg else {
            continue;
        };
        let bytes = payload.len() as u64;
        let send_fut = send_fragmented(writer, payload, opcode);
        tokio::pin!(send_fut);

        // 分片直写期间继续监听读端，及时响应对端 Ping/Pong 与读错立即取消；
        // 仅当下一条数据消息到达而当前写端尚未完成时暂存一帧并标记暂停读取，防止反向探活误杀。
        let write_res = loop {
            if pending.is_some() {
                let _paused = PauseGuard::enter(ctx.src_read_paused);
                break send_fut.await;
            }
            tokio::select! {
                res = &mut send_fut => break res,
                item = reader.next() => match classify_incoming(item, direction, ctx.src_seen) {
                    Incoming::Data(p, op) => pending = Some((p, op)),
                    Incoming::Control => {}
                    Incoming::End(reason) => {
                        if is_graceful_read_end(reason)
                            && matches!(timeout(RELAY_CLOSE_TIMEOUT, &mut send_fut).await, Ok(Ok(())))
                        {
                            ctx.forwarded_bytes.fetch_add(bytes, Ordering::Relaxed);
                        }
                        return reason;
                    }
                }
            }
        };
        match write_res {
            Ok(()) => {
                ctx.forwarded_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Err(err) => {
                warn!(direction, bytes, error = %err, "中继转发失败");
                return if to_link {
                    "link_write_error"
                } else {
                    "hub_write_error"
                };
            }
        }
    }
}

#[cfg(test)]
#[path = "pipe_tests.rs"]
mod tests;
