//! 中继双向 WebSocket 桥接、双向 Ping 探活、在途字节反压与 64 KiB 标准 RFC 6455 分片直写转发。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::{LimitedStream, WS_WRITE_TIMEOUT, send_fragmented};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::frame_gate::{FrameGate, FrameQuotaHandle};
use crate::guard::PrefixedStream;
pub(crate) use crate::quota::InflightQuota;
use crate::quota::QuotaPermit;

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
pub(crate) struct BridgeTiming {
    pub(crate) ping_interval: Duration,
    pub(crate) max_missed_pongs: u8,
    #[cfg(test)]
    pub(crate) paused_tick_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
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

pub(crate) type WsStream = WebSocketStream<FrameGate<PrefixedStream<LimitedStream<TcpStream>>>>;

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

pub(crate) async fn pipe_bidirectional_gated<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    quota: InflightQuota,
    shutdown: watch::Receiver<bool>,
    link_gate: FrameQuotaHandle,
    hub_gate: FrameQuotaHandle,
) -> BridgeEnd {
    pipe_bidirectional_inner(
        link_ws,
        hub_ws,
        early,
        PipeOptions {
            timing: BridgeTiming::default(),
            quota,
            shutdown: Some(shutdown),
            link_gate: Some(link_gate),
            hub_gate: Some(hub_gate),
        },
    )
    .await
}

#[cfg(test)]
pub(crate) async fn pipe_bidirectional<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
) -> BridgeEnd {
    pipe_bidirectional_inner(link_ws, hub_ws, early, PipeOptions::default()).await
}

#[cfg(test)]
async fn pipe_bidirectional_with_timing<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    timing: BridgeTiming,
) -> BridgeEnd {
    pipe_bidirectional_inner(
        link_ws,
        hub_ws,
        early,
        PipeOptions {
            timing,
            ..PipeOptions::default()
        },
    )
    .await
}

#[cfg(test)]
pub(crate) async fn pipe_bidirectional_with_quota<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    timing: BridgeTiming,
    quota: InflightQuota,
) -> BridgeEnd {
    pipe_bidirectional_inner(
        link_ws,
        hub_ws,
        early,
        PipeOptions {
            timing,
            quota,
            ..PipeOptions::default()
        },
    )
    .await
}

#[derive(Default)]
struct PipeOptions {
    timing: BridgeTiming,
    quota: InflightQuota,
    shutdown: Option<watch::Receiver<bool>>,
    link_gate: Option<FrameQuotaHandle>,
    hub_gate: Option<FrameQuotaHandle>,
}

async fn pipe_bidirectional_inner<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    early: Vec<Message>,
    opts: PipeOptions,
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
        timing: opts.timing.clone(),
        quota: opts.quota.clone(),
        gate_handle: opts.link_gate,
    };
    let to_link_ctx = PumpContext {
        direction: "hub→link",
        src_seen: &hub_seen,
        dst_seen: &link_seen,
        src_read_paused: &hub_read_paused,
        dst_read_paused: &link_read_paused,
        forwarded_bytes: &to_link,
        timing: opts.timing,
        quota: opts.quota,
        gate_handle: opts.hub_gate,
    };
    let shutdown = opts.shutdown;
    let wait_shutdown = async move {
        if let Some(mut rx) = shutdown {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        } else {
            std::future::pending::<()>().await;
        }
    };
    let reason = tokio::select! {
        biased;
        () = wait_shutdown => "relay_shutdown",
        r = pump(link_rx, &mut hub_tx, to_hub_ctx) => r,
        r = pump(hub_rx, &mut link_tx, to_link_ctx) => r,
    };
    if is_graceful_read_end(reason) || reason == "relay_shutdown" {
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
    quota: InflightQuota,
    gate_handle: Option<FrameQuotaHandle>,
}

struct PendingFrame {
    payload: Bytes,
    opcode: Data,
    permit: Option<QuotaPermit>,
}

enum Incoming {
    Data(Bytes, Data),
    Control,
    End(&'static str),
}

enum QuotaWait {
    Acquired(QuotaPermit),
    Closed(&'static str),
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
    let dst_paused = ctx.dst_read_paused.load(Ordering::Acquire);
    let src_paused = ctx.src_read_paused.load(Ordering::Acquire);
    if dst_paused && !src_paused {
        // 仅单侧受背压暂停读取时免除对端探活误杀；双侧同时暂停时必须恢复探活，防止双黑洞死链永不回收。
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

/// 等待全局在途字节配额：期间挂起本侧读并置位 `PauseGuard`，同时继续驱动对端 Ping 探活
/// 并持续轮询本侧 `reader.next()`（帧级门控已阻断超额数据帧），保证 Link 断开后秒级传播 Close/EOF。
async fn acquire_quota_with_ping(
    reader: &mut (impl StreamExt<Item = Result<Message, WsError>> + Unpin),
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: &PumpContext<'_>,
    ticker: &mut tokio::time::Interval,
    missed_pongs: &mut u8,
    pending: &mut Option<PendingFrame>,
    cost: usize,
) -> QuotaWait {
    let _paused = PauseGuard::enter(ctx.src_read_paused);
    let acquire = ctx.quota.acquire_cost(cost);
    tokio::pin!(acquire);
    loop {
        tokio::select! {
            biased;
            _ = ticker.tick() => {
                if let Some(reason) = on_ping_tick(writer, ctx, missed_pongs).await {
                    return QuotaWait::Closed(reason);
                }
            }
            permit = &mut acquire => return QuotaWait::Acquired(permit),
            item = reader.next(), if pending.is_none() => match classify_incoming(item, ctx.direction, ctx.src_seen) {
                Incoming::Data(p, op) => {
                    let p_permit = ctx
                        .gate_handle
                        .as_ref()
                        .and_then(FrameQuotaHandle::pop_completed);
                    *pending = Some(PendingFrame {
                        payload: p,
                        opcode: op,
                        permit: p_permit,
                    });
                }
                Incoming::Control => {}
                Incoming::End(reason) => return QuotaWait::Closed(reason),
            }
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
    let mut pending: Option<PendingFrame> = None;
    let direction = ctx.direction;
    let to_link = direction == "hub→link";

    loop {
        // 探活优先于单向洪泛：即便源端持续推流或已有待发消息，对端静默失活也能按期触发 Ping 并及时收尾。
        let next_frame = if pending.is_some() {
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
            // 即使全局配额暂时归零，空闲桥接仍须持续轮询 reader.next() 以及时传播 Close/EOF 并释放槽位。
            tokio::select! {
                biased;
                _ = ticker.tick() => {
                    if let Some(reason) = on_ping_tick(writer, &ctx, &mut missed_pongs).await {
                        return reason;
                    }
                    continue;
                }
                item = reader.next() => match classify_incoming(item, direction, ctx.src_seen) {
                    Incoming::Data(payload, opcode) => {
                        let permit = ctx
                            .gate_handle
                            .as_ref()
                            .and_then(FrameQuotaHandle::pop_completed);
                        Some(PendingFrame {
                            payload,
                            opcode,
                            permit,
                        })
                    }
                    Incoming::Control => continue,
                    Incoming::End(reason) => return reason,
                }
            }
        };
        let Some(PendingFrame {
            payload,
            opcode,
            permit,
        }) = next_frame
        else {
            continue;
        };
        let payload_len = payload.len();
        let bytes = payload_len as u64;
        let inflight_permit = match permit.or_else(|| ctx.quota.try_acquire(payload_len)) {
            Some(p) => p,
            None => {
                let cost = ctx.quota.permit_cost(payload_len);
                match acquire_quota_with_ping(
                    &mut reader,
                    writer,
                    &ctx,
                    &mut ticker,
                    &mut missed_pongs,
                    &mut pending,
                    cost,
                )
                .await
                {
                    QuotaWait::Acquired(p) => p,
                    QuotaWait::Closed(reason) => return reason,
                }
            }
        };
        let send_fut = send_fragmented(writer, payload, opcode);
        tokio::pin!(send_fut);

        // 分片直写期间按单方向字节上限与全局剩余配额动态决定是否继续监听读端：
        // 超过单方向反压阈值、已暂存一帧或全局剩余不足单方向预算时提前暂停上游预读，防止内存放大。
        let write_res = loop {
            if pending.is_some()
                || payload_len >= ctx.quota.dir_limit()
                || ctx.quota.available() < ctx.quota.dir_limit()
            {
                let _paused = PauseGuard::enter(ctx.src_read_paused);
                break send_fut.await;
            }
            tokio::select! {
                res = &mut send_fut => break res,
                item = reader.next() => match classify_incoming(item, direction, ctx.src_seen) {
                    Incoming::Data(p, op) => {
                        let p_permit = ctx
                            .gate_handle
                            .as_ref()
                            .and_then(FrameQuotaHandle::pop_completed)
                            .or_else(|| ctx.quota.try_acquire(p.len()));
                        pending = Some(PendingFrame {
                            payload: p,
                            opcode: op,
                            permit: p_permit,
                        });
                    }
                    Incoming::Control => {}
                    Incoming::End(reason) => {
                        if is_graceful_read_end(reason) {
                            // 复用 send_fragmented 自带的进展/总超时，避免 2s 截断尾帧并误发干净 Close。
                            match send_fut.await {
                                Ok(()) => {
                                    ctx.forwarded_bytes.fetch_add(bytes, Ordering::Relaxed);
                                    return reason;
                                }
                                Err(err) => {
                                    warn!(direction, bytes, error = %err, "优雅关闭前冲刷在途尾帧失败");
                                    return if to_link {
                                        "link_write_error"
                                    } else {
                                        "hub_write_error"
                                    };
                                }
                            }
                        }
                        return reason;
                    }
                }
            }
        };
        drop(inflight_permit);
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
#[path = "pipe_resilience_tests.rs"]
mod resilience_tests;
#[cfg(test)]
#[path = "pipe_tests.rs"]
mod tests;
