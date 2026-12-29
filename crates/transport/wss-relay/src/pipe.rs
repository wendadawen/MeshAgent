//! 中继双向 WebSocket 桥接、半关闭/优雅停机在途冲刷与 64 KiB 标准 RFC 6455 分片直写转发。

#[path = "pipe_probe.rs"]
mod probe;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::{DeferCloseStream, LimitedStream, send_fragmented};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::frame_gate::{FrameGate, FrameQuotaHandle};
use crate::guard::PrefixedStream;
pub(crate) use crate::quota::InflightQuota;
pub(crate) use probe::BridgeTiming;
use probe::on_ping_tick;
use probe::{
    Incoming, PauseGuard, PendingFrame, PumpContext, QuotaWait, WriteGuard,
    acquire_quota_with_ping, classify_incoming, is_graceful_read_end, wait_after_defer_close,
    wait_stop,
};
#[cfg(test)]
use tokio_tungstenite::tungstenite::Bytes;
#[cfg(test)]
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;

const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// 单次桥接结束摘要（仅含脱敏计数与原因，供可观测日志定位断连根因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BridgeEnd {
    pub reason: &'static str,
    pub to_link: u64,
    pub to_hub: u64,
}

pub(crate) type WsStream =
    WebSocketStream<DeferCloseStream<FrameGate<PrefixedStream<LimitedStream<TcpStream>>>>>;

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
pub(crate) async fn pipe_bidirectional_gated_with_timing<S: AsyncRead + AsyncWrite + Unpin>(
    link_ws: WebSocketStream<S>,
    hub_ws: WebSocketStream<S>,
    timing: BridgeTiming,
    quota: InflightQuota,
    shutdown: watch::Receiver<bool>,
    link_gate: FrameQuotaHandle,
    hub_gate: FrameQuotaHandle,
) -> BridgeEnd {
    pipe_bidirectional_inner(
        link_ws,
        hub_ws,
        Vec::new(),
        PipeOptions {
            timing,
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
    let to_hub_writing = AtomicBool::new(false);
    let to_link_writing = AtomicBool::new(false);
    let to_hub_write_notify = Notify::new();
    let to_link_write_notify = Notify::new();
    let (hub_stop_tx, hub_stop_rx) = watch::channel(false);
    let (link_stop_tx, link_stop_rx) = watch::channel(false);
    let to_hub = AtomicU64::new(0);
    let to_link = AtomicU64::new(0);
    let link_gate = opts.link_gate;
    let hub_gate = opts.hub_gate;
    let to_hub_defer = hub_gate.as_ref().map(FrameQuotaHandle::defer_close);
    let to_link_defer = link_gate.as_ref().map(FrameQuotaHandle::defer_close);
    let to_hub_ctx = PumpContext {
        direction: "link→hub",
        src_seen: &link_seen,
        dst_seen: &hub_seen,
        src_read_paused: &link_read_paused,
        dst_read_paused: &hub_read_paused,
        writing: &to_hub_writing,
        write_notify: &to_hub_write_notify,
        peer_writing: &to_link_writing,
        peer_write_notify: &to_link_write_notify,
        forwarded_bytes: &to_hub,
        timing: opts.timing.clone(),
        quota: opts.quota.clone(),
        gate_handle: link_gate.clone(),
        dst_gate_handle: hub_gate.clone(),
        dst_defer_close: to_hub_defer,
        shutdown: opts.shutdown.clone(),
        peer_closed: hub_stop_rx,
    };
    let to_link_ctx = PumpContext {
        direction: "hub→link",
        src_seen: &hub_seen,
        dst_seen: &link_seen,
        src_read_paused: &hub_read_paused,
        dst_read_paused: &link_read_paused,
        writing: &to_link_writing,
        write_notify: &to_link_write_notify,
        peer_writing: &to_hub_writing,
        peer_write_notify: &to_hub_write_notify,
        forwarded_bytes: &to_link,
        timing: opts.timing,
        quota: opts.quota,
        gate_handle: hub_gate,
        dst_gate_handle: link_gate,
        dst_defer_close: to_link_defer,
        shutdown: opts.shutdown,
        peer_closed: link_stop_rx,
    };
    let (reason, other_reason) = {
        let to_hub_fut = pump(link_rx, &mut hub_tx, to_hub_ctx);
        let to_link_fut = pump(hub_rx, &mut link_tx, to_link_ctx);
        tokio::pin!(to_hub_fut);
        tokio::pin!(to_link_fut);
        tokio::select! {
            r = &mut to_hub_fut => {
                let drain = is_graceful_read_end(r) || r == "relay_shutdown";
                let other = if drain {
                    let _ = link_stop_tx.send(true);
                    if to_link_writing.load(Ordering::Acquire) || r == "relay_shutdown" {
                        Some(to_link_fut.as_mut().await)
                    } else {
                        None
                    }
                } else {
                    None
                };
                (r, other)
            }
            r = &mut to_link_fut => {
                let drain = is_graceful_read_end(r) || r == "relay_shutdown";
                let other = if drain {
                    let _ = hub_stop_tx.send(true);
                    if to_hub_writing.load(Ordering::Acquire) || r == "relay_shutdown" {
                        Some(to_hub_fut.as_mut().await)
                    } else {
                        None
                    }
                } else {
                    None
                };
                (r, other)
            }
        }
    };
    let final_reason = match other_reason {
        Some(other)
            if !is_graceful_read_end(other)
                && other != "relay_shutdown"
                && other != "peer_closed" =>
        {
            other
        }
        _ => reason,
    };
    if is_graceful_read_end(final_reason) || final_reason == "relay_shutdown" {
        tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
    }
    BridgeEnd {
        reason: final_reason,
        to_link: to_link.load(Ordering::Relaxed),
        to_hub: to_hub.load(Ordering::Relaxed),
    }
}

async fn pump(
    mut reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: PumpContext<'_>,
) -> &'static str {
    let mut shutdown = ctx.shutdown.clone();
    let mut peer_closed = ctx.peer_closed.clone();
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
        // 探活与停机信号优先于单向洪泛；被动 `Close` 已由 `FrameGate` + `DeferCloseControl` 安全延迟，无需暂停反向读取。
        let next_frame = if pending.is_some() {
            tokio::select! {
                biased;
                stop = wait_stop(&mut shutdown, &mut peer_closed) => return stop,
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
                stop = wait_stop(&mut shutdown, &mut peer_closed) => return stop,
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
        let inflight_permit = if payload_len == 0 {
            permit
        } else {
            match permit.or_else(|| ctx.quota.try_acquire(payload_len)) {
                Some(p) => Some(p),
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
                        QuotaWait::Acquired(p) => Some(p),
                        QuotaWait::Closed(reason) => return reason,
                    }
                }
            }
        };
        let _send_defer = match ctx.dst_defer_close.as_ref() {
            Some(ctrl) => match ctrl.try_enter_send() {
                Some(guard) => Some(guard),
                None => {
                    drop(inflight_permit);
                    // 对端已收到完整 Close 帧；若反向泵正在写尾帧，持续等待其完成冲刷后再收敛，
                    // 避免 2s 后误以 peer_closed 截断反向尾帧。
                    return wait_after_defer_close(
                        &mut shutdown,
                        &mut peer_closed,
                        ctx.peer_writing,
                        ctx.peer_write_notify,
                        RELAY_CLOSE_TIMEOUT,
                    )
                    .await;
                }
            },
            None => None,
        };
        let _writing_guard = WriteGuard::enter(ctx.writing, ctx.write_notify);
        let send_fut = send_fragmented(writer, payload, opcode);
        tokio::pin!(send_fut);
        let mut stop_after_send: Option<&'static str> = None;

        // 分片直写期间遇停机或对端半关闭时不中途截断多片消息，暂停预读并等待当前 FIN=1 冲刷完成。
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
                stop = wait_stop(&mut shutdown, &mut peer_closed) => {
                    stop_after_send = Some(stop);
                    let _paused = PauseGuard::enter(ctx.src_read_paused);
                    break send_fut.await;
                }
                item = reader.next() => match classify_incoming(item, direction, ctx.src_seen) {
                    Incoming::Data(p, op) => {
                        let p_permit = ctx
                            .gate_handle
                            .as_ref()
                            .and_then(FrameQuotaHandle::pop_completed)
                            .or_else(|| {
                                if p.is_empty() {
                                    None
                                } else {
                                    ctx.quota.try_acquire(p.len())
                                }
                            });
                        pending = Some(PendingFrame {
                            payload: p,
                            opcode: op,
                            permit: p_permit,
                        });
                    }
                    Incoming::Control => {}
                    Incoming::End(reason) => {
                        if is_graceful_read_end(reason) {
                            stop_after_send = Some(reason);
                            let _paused = PauseGuard::enter(ctx.src_read_paused);
                            break send_fut.await;
                        }
                        return reason;
                    }
                }
            }
        };
        drop(_send_defer);
        drop(_writing_guard);
        drop(inflight_permit);
        match write_res {
            Ok(()) => {
                ctx.forwarded_bytes.fetch_add(bytes, Ordering::Relaxed);
                if let Some(reason) = stop_after_send {
                    return reason;
                }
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
#[path = "pipe_slow_close_tests.rs"]
mod slow_close_tests;
#[cfg(test)]
#[path = "pipe_tests.rs"]
mod tests;
