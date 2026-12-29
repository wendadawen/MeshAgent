//! 中继桥接单侧静默 Ping 探活、入站帧分类与背压暂停守卫。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{DeferCloseControl, WS_WRITE_TIMEOUT};
use tokio::sync::{Notify, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::frame_gate::FrameQuotaHandle;
use crate::quota::{InflightQuota, QuotaPermit};

/// 桥接数据通道单侧静默探活周期：对端超过该时长无任何入站帧时主动发送 WebSocket Ping。
pub(super) const BRIDGE_PING_INTERVAL: Duration = Duration::from_secs(20);
/// 连续错失 3 次 Ping 回执（第 4 轮静默，约 60–80 秒，与 `/hub` 控制通道一致）即判定死桥并回收，
/// 避免移动端短时息屏/切网/弱网抖动被过早误杀。
pub(super) const BRIDGE_MAX_MISSED_PONGS: u8 = 3;

pub(super) struct PauseGuard<'a>(&'a AtomicBool);

impl<'a> PauseGuard<'a> {
    pub(super) fn enter(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 写端活跃守卫：进入与退出均广播唤醒反向泵，防止并发慢写期间 `try_enter_send() == None` 误超时截断尾帧。
pub(super) struct WriteGuard<'a> {
    flag: &'a AtomicBool,
    notify: &'a Notify,
}

impl<'a> WriteGuard<'a> {
    pub(super) fn enter(flag: &'a AtomicBool, notify: &'a Notify) -> Self {
        flag.store(true, Ordering::Release);
        notify.notify_waiters();
        Self { flag, notify }
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        self.notify.notify_waiters();
    }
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

pub(super) struct PumpContext<'a> {
    pub(super) direction: &'static str,
    pub(super) src_seen: &'a AtomicBool,
    pub(super) dst_seen: &'a AtomicBool,
    pub(super) src_read_paused: &'a AtomicBool,
    pub(super) dst_read_paused: &'a AtomicBool,
    pub(super) writing: &'a AtomicBool,
    pub(super) write_notify: &'a Notify,
    pub(super) peer_writing: &'a AtomicBool,
    pub(super) peer_write_notify: &'a Notify,
    pub(super) forwarded_bytes: &'a AtomicU64,
    pub(super) timing: BridgeTiming,
    pub(super) quota: InflightQuota,
    pub(super) gate_handle: Option<FrameQuotaHandle>,
    pub(super) dst_gate_handle: Option<FrameQuotaHandle>,
    pub(super) dst_defer_close: Option<DeferCloseControl>,
    pub(super) shutdown: Option<watch::Receiver<bool>>,
    pub(super) peer_closed: watch::Receiver<bool>,
}

impl PumpContext<'_> {
    pub(super) fn src_gate_waiting(&self) -> bool {
        self.gate_handle
            .as_ref()
            .is_some_and(FrameQuotaHandle::is_waiting_quota)
    }

    pub(super) fn dst_gate_waiting(&self) -> bool {
        self.dst_gate_handle
            .as_ref()
            .is_some_and(FrameQuotaHandle::is_waiting_quota)
    }
}

pub(super) struct PendingFrame {
    pub(super) payload: Bytes,
    pub(super) opcode: Data,
    pub(super) permit: Option<QuotaPermit>,
}

pub(super) enum Incoming {
    Data(Bytes, Data),
    Control,
    End(&'static str),
}

pub(super) enum QuotaWait {
    Acquired(QuotaPermit),
    Closed(&'static str),
}

pub(super) fn is_graceful_read_end(reason: &str) -> bool {
    matches!(reason, "hub_close" | "link_close" | "hub_eof" | "link_eof")
}

pub(super) fn classify_incoming(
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

pub(super) async fn on_ping_tick(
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
    let dst_paused = ctx.dst_read_paused.load(Ordering::Acquire) || ctx.dst_gate_waiting();
    let src_paused = ctx.src_read_paused.load(Ordering::Acquire) || ctx.src_gate_waiting();
    if dst_paused && !src_paused {
        // 仅单侧受背压暂停读取时免除对端探活误杀；双侧同时暂停时必须恢复探活，防止双黑洞死链永不回收。
        *missed_pongs = 0;
        #[cfg(test)]
        if let Some(notify_tx) = &ctx.timing.paused_tick_tx {
            let _ = notify_tx.send(());
        }
        return None;
    }
    // 借用 DeferCloseGuard 原子阻断探活与被动 Close 递交竞态；若对端已进入 peer_closing，跳过发 Ping 等待正常收尾排空。
    let _ping_defer = match ctx.dst_defer_close.as_ref() {
        Some(ctrl) => match ctrl.try_enter_send() {
            Some(guard) => Some(guard),
            None => return None,
        },
        None => None,
    };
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

pub(super) async fn wait_flag(rx: &mut Option<watch::Receiver<bool>>) {
    if let Some(rx) = rx.as_mut() {
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    } else {
        std::future::pending::<()>().await;
    }
}

pub(super) async fn wait_stop(
    shutdown: &mut Option<watch::Receiver<bool>>,
    peer_closed: &mut watch::Receiver<bool>,
) -> &'static str {
    let wait_peer = async {
        while !*peer_closed.borrow_and_update() {
            if peer_closed.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        biased;
        () = wait_flag(shutdown) => "relay_shutdown",
        () = wait_peer => "peer_closed",
    }
}

/// 收到被动 `Close` 后等待反向泵收尾：若反向泵正在写尾帧，持续等待其冲刷完成（其自身已受
/// `WS_WRITE_TIMEOUT` / `WS_MESSAGE_TIMEOUT` 封顶）；仅在反向泵未写作时按 `close_timeout` 收敛。
pub(super) async fn wait_after_defer_close(
    shutdown: &mut Option<watch::Receiver<bool>>,
    peer_closed: &mut watch::Receiver<bool>,
    peer_writing: &AtomicBool,
    peer_write_notify: &Notify,
    close_timeout: Duration,
) -> &'static str {
    loop {
        let notified = peer_write_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if peer_writing.load(Ordering::Acquire) {
            tokio::select! {
                stop = wait_stop(shutdown, peer_closed) => return stop,
                () = &mut notified => continue,
            }
        }
        match timeout(close_timeout, async {
            tokio::select! {
                stop = wait_stop(shutdown, peer_closed) => Some(stop),
                () = &mut notified => None,
            }
        })
        .await
        {
            Ok(Some(stop)) => return stop,
            Ok(None) => continue,
            Err(_) => return "peer_closed",
        }
    }
}

/// 等待全局在途字节配额：期间挂起本侧读并置位 `PauseGuard`，同时继续驱动对端 Ping 探活
/// 并持续轮询本侧 `reader.next()`（帧级门控已阻断超额数据帧），保证 Link 断开后秒级传播 Close/EOF。
pub(super) async fn acquire_quota_with_ping(
    reader: &mut (impl StreamExt<Item = Result<Message, WsError>> + Unpin),
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: &PumpContext<'_>,
    ticker: &mut tokio::time::Interval,
    missed_pongs: &mut u8,
    pending: &mut Option<PendingFrame>,
    cost: usize,
) -> QuotaWait {
    let mut shutdown = ctx.shutdown.clone();
    let mut peer_closed = ctx.peer_closed.clone();
    let _paused = PauseGuard::enter(ctx.src_read_paused);
    let acquire = ctx.quota.acquire_cost(cost);
    tokio::pin!(acquire);
    loop {
        tokio::select! {
            biased;
            stop = wait_stop(&mut shutdown, &mut peer_closed) => return QuotaWait::Closed(stop),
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
