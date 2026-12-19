//! 中继双向 WebSocket 桥接、双向 Ping 探活与 64 KiB 标准 RFC 6455 分片转发。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream};
use mesh_transport::shared::{MAX_WS_FRAME_BYTES, WS_MESSAGE_TIMEOUT, WS_WRITE_TIMEOUT};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, warn};

use crate::guard::{LimitedStream, PrefixedStream};

const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// 桥接数据通道单侧静默探活周期：对端超过该时长无任何入站帧时主动发送 WebSocket Ping。
const BRIDGE_PING_INTERVAL: Duration = Duration::from_secs(20);
/// 连续错失 3 次 Ping 回执（第 4 轮静默，约 60–80 秒，与 `/hub` 控制通道一致）即判定死桥并回收，
/// 避免移动端短时息屏/切网/弱网抖动被 24–36 秒过早误杀。
const BRIDGE_MAX_MISSED_PONGS: u8 = 3;
/// 分片级转发通道容量（每片 ≤ 64 KiB），消除整消息排队槽导致的 3 倍内存放大。
const CHUNK_CHANNEL_CAP: usize = 4;
/// 超过通道整窗（4×64 KiB = 256 KiB）的大消息在写端排空并释放底内存前不预读下一条消息，
/// 避免 36 MiB 级连续上传在堆上双份驻留，同时保留窗口内小/中消息的 Ping/Pong 响应能力。
const LARGE_DRAIN_GATE_BYTES: usize = CHUNK_CHANNEL_CAP * MAX_WS_FRAME_BYTES;
/// 全局在途转发字节预算（256 MiB，按 4 KiB 为 1 计量单位），防止多桥大消息并发耗尽内存。
const BUDGET_UNIT_BYTES: usize = 4 * 1024;
const GLOBAL_INFLIGHT_UNITS: usize = (256 * 1024 * 1024) / BUDGET_UNIT_BYTES;
/// 大消息等待全局在途预算的上限：超时即断开该慢桥，杜绝无限停读并屏蔽反向 Ping。
const BUDGET_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

fn global_inflight_budget() -> &'static Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET.get_or_init(|| Arc::new(Semaphore::new(GLOBAL_INFLIGHT_UNITS)))
}

struct RelayChunk {
    payload: Bytes,
    opcode: Data,
    fin: bool,
    /// 仅挂载在消息末片，写端刷出并释放该消息后立即归还全局在途字节配额。
    _budget: Option<OwnedSemaphorePermit>,
    /// 仅挂载在大消息末片，写端排空该片后释放通道通知读泵再读下一条大消息，避免堆上双份驻留。
    _drained: Option<oneshot::Sender<()>>,
}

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
    budget: Arc<Semaphore>,
    budget_wait_timeout: Duration,
    #[cfg(test)]
    paused_tick_tx: Option<mpsc::UnboundedSender<()>>,
}

impl Default for BridgeTiming {
    fn default() -> Self {
        Self {
            ping_interval: BRIDGE_PING_INTERVAL,
            max_missed_pongs: BRIDGE_MAX_MISSED_PONGS,
            budget: Arc::clone(global_inflight_budget()),
            budget_wait_timeout: BUDGET_WAIT_TIMEOUT,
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
    tokio::join!(close_ws(&mut hub_tx, "hub"), close_ws(&mut link_tx, "link"));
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

fn is_graceful_read_end(reason: &str) -> bool {
    matches!(reason, "hub_close" | "link_close" | "hub_eof" | "link_eof")
}

async fn pump(
    reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: PumpContext<'_>,
) -> &'static str {
    // 分片级（≤64 KiB）有界流解耦读写：取消整消息排队槽以压低内存峰值，同时在读泵受下游写背压
    // 暂停消费时通过 `src_read_paused` 通知反向探活，避免多帧背压期间误杀健康发送端。
    let (tx, mut rx) = mpsc::channel::<RelayChunk>(CHUNK_CHANNEL_CAP);
    let read_fut = read_pump(
        reader,
        tx,
        ctx.direction,
        ctx.src_seen,
        ctx.src_read_paused,
        &ctx.timing,
    );
    let write_fut = write_pump(&mut rx, writer, &ctx);
    tokio::pin!(read_fut);
    tokio::pin!(write_fut);
    tokio::select! {
        reason = &mut write_fut => reason,
        reason = &mut read_fut => {
            if is_graceful_read_end(reason) {
                let _ = timeout(RELAY_CLOSE_TIMEOUT, &mut write_fut).await;
            }
            reason
        }
    }
}

async fn acquire_inflight_budget(
    bytes: usize,
    budget: &Arc<Semaphore>,
    wait_timeout: Duration,
    to_link: bool,
) -> Result<Option<OwnedSemaphorePermit>, &'static str> {
    // 单帧小消息（≤64 KiB）豁免全局大消息信号量，彻底杜绝大传输造成全服心跳/RPC 队头饿死。
    if bytes <= MAX_WS_FRAME_BYTES {
        return Ok(None);
    }
    let units = u32::try_from(bytes.div_ceil(BUDGET_UNIT_BYTES).max(1))
        .unwrap_or(u32::MAX)
        .min(u32::try_from(GLOBAL_INFLIGHT_UNITS).unwrap_or(u32::MAX));
    if let Ok(permit) = Arc::clone(budget).try_acquire_many_owned(units) {
        return Ok(Some(permit));
    }
    // 等预算期间不置 `src_read_paused`，并加有界超时：避免无限停读同时屏蔽反向 Ping 探活。
    match timeout(wait_timeout, Arc::clone(budget).acquire_many_owned(units)).await {
        Ok(Ok(permit)) => Ok(Some(permit)),
        Ok(Err(_)) | Err(_) => Err(if to_link {
            "hub_budget_timeout"
        } else {
            "link_budget_timeout"
        }),
    }
}

async fn wait_prev_large_drained(
    prev: Option<oneshot::Receiver<()>>,
    tx: &mpsc::Sender<RelayChunk>,
    src_read_paused: &AtomicBool,
) -> bool {
    let Some(done_rx) = prev else {
        return true;
    };
    let _paused = PauseGuard::enter(src_read_paused);
    tokio::select! {
        _ = done_rx => !tx.is_closed(),
        _ = tx.closed() => false,
    }
}

async fn send_chunk(
    tx: &mpsc::Sender<RelayChunk>,
    chunk: RelayChunk,
    src_read_paused: &AtomicBool,
) -> bool {
    match tx.try_send(chunk) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(chunk)) => {
            let _paused = PauseGuard::enter(src_read_paused);
            tx.send(chunk).await.is_ok()
        }
    }
}

async fn read_pump(
    mut reader: impl StreamExt<Item = Result<Message, WsError>> + Unpin,
    tx: mpsc::Sender<RelayChunk>,
    direction: &'static str,
    src_seen: &AtomicBool,
    src_read_paused: &AtomicBool,
    timing: &BridgeTiming,
) -> &'static str {
    let to_link = direction == "hub→link";
    let mut prev_large_drained: Option<oneshot::Receiver<()>> = None;
    loop {
        if !wait_prev_large_drained(prev_large_drained.take(), &tx, src_read_paused).await {
            return if to_link {
                "link_write_error"
            } else {
                "hub_write_error"
            };
        }
        let Some(item) = reader.next().await else {
            break;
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
        src_seen.store(true, Ordering::Release);
        let bytes = msg.len();
        let (mut payload, mut opcode) = match msg {
            Message::Binary(data) => (data, Data::Binary),
            Message::Text(data) => (data.into(), Data::Text),
            Message::Close(frame) => {
                debug!(direction, bytes, code = ?frame.map(|f| f.code), "中继收到对端关闭帧");
                return if to_link { "hub_close" } else { "link_close" };
            }
            // Ping/Pong 只属于当前这条连接，继续读取会驱动协议栈刷出自动回执。
            _ => continue,
        };
        let mut budget = match acquire_inflight_budget(
            bytes,
            &timing.budget,
            timing.budget_wait_timeout,
            to_link,
        )
        .await
        {
            Ok(b) => b,
            Err(reason) => {
                warn!(
                    direction,
                    bytes, reason, "中继等待大消息在途预算超时，断开慢桥"
                );
                return reason;
            }
        };
        let mut drained_tx = if bytes > LARGE_DRAIN_GATE_BYTES {
            let (dtx, drx) = oneshot::channel();
            prev_large_drained = Some(drx);
            Some(dtx)
        } else {
            None
        };
        // 拆为 ≤64 KiB 分片流式推给写泵，空消息同样发单个 FIN 帧。
        loop {
            let part = payload.split_to(payload.len().min(MAX_WS_FRAME_BYTES));
            let fin = payload.is_empty();
            let chunk = RelayChunk {
                payload: part,
                opcode,
                fin,
                _budget: if fin { budget.take() } else { None },
                _drained: if fin { drained_tx.take() } else { None },
            };
            if !send_chunk(&tx, chunk, src_read_paused).await {
                return if to_link {
                    "link_write_error"
                } else {
                    "hub_write_error"
                };
            }
            if fin {
                break;
            }
            opcode = Data::Continue;
        }
    }
    debug!(direction, "中继对端已断开");
    if to_link { "hub_eof" } else { "link_eof" }
}

async fn write_pump(
    rx: &mut mpsc::Receiver<RelayChunk>,
    writer: &mut (impl SinkExt<Message, Error = WsError> + Unpin),
    ctx: &PumpContext<'_>,
) -> &'static str {
    let mut ticker = interval_at(
        Instant::now() + ctx.timing.ping_interval,
        ctx.timing.ping_interval,
    );
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut missed_pongs: u8 = 0;
    let mut msg_deadline: Option<Instant> = None;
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
                if ctx.dst_read_paused.load(Ordering::Acquire) {
                    // 目标端读泵正受本侧慢接收背压阻塞，不能将对端误判为 Ping 失活。
                    missed_pongs = 0;
                    #[cfg(test)]
                    if let Some(notify_tx) = &ctx.timing.paused_tick_tx {
                        let _ = notify_tx.send(());
                    }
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
            item = rx.recv() => item,
        };
        let Some(chunk) = item else {
            return if to_link { "hub_eof" } else { "link_eof" };
        };
        let now = Instant::now();
        let total_deadline = match (chunk.opcode, msg_deadline) {
            (Data::Continue, Some(d)) => d,
            _ => {
                let d = now + WS_MESSAGE_TIMEOUT;
                msg_deadline = Some(d);
                d
            }
        };
        let until = total_deadline.min(now + WS_WRITE_TIMEOUT);
        let bytes = chunk.payload.len();
        let frame = Frame::message(chunk.payload, OpCode::Data(chunk.opcode), chunk.fin);
        match timeout_at(until, writer.send(Message::Frame(frame))).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(direction, bytes, error = %err, "中继转发失败");
                return if to_link {
                    "link_write_error"
                } else {
                    "hub_write_error"
                };
            }
            Err(_) => {
                warn!(direction, bytes, "中继转发写入超时");
                return if to_link {
                    "link_write_error"
                } else {
                    "hub_write_error"
                };
            }
        }
        if chunk.fin {
            msg_deadline = None;
        }
        ctx.forwarded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[path = "pipe_tests.rs"]
mod tests;
