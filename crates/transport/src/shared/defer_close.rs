//! WebSocket 被动 `Close` 帧延迟递交原语（供 `WsChannel` 与 `wss-relay` 共用）。
//!
//! - `tokio-tungstenite` 读入对端 `Close` 帧会立即切换为 `ClosedByPeer` 并排队回执，
//!   若此时写端正在分片发送 `> 64 KiB` 消息，将触发 `SendAfterClosing` 或中途插入 `Close`。
//! - 本模块在不暂停任何数据帧与 `Ping`/`Pong` 读取的前提下，仅在存在在途出站发送时将
//!   单个 `Close` 帧（RFC 6455 硬限 ≤ 139 字节）暂存于栈缓冲，待在途发送完成后立刻递交，
//!   彻底消除双向大帧传输死锁与关闭竞态。

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;

use super::stream::FrameReadBuf;

/// RFC 6455 合法 `Close` 控制帧最大字节数（14 字节帧头 + 125 字节载荷）。
pub const MAX_WS_CLOSE_FRAME_BYTES: usize = 14 + 125;
/// 激活后批量入站读缓冲大小（16 KiB），单次 `poll_read` 可连续解析拼接多个就绪帧。
const DEFER_CLOSE_READ_BUF_BYTES: usize = 16 * 1024;

/// 按 RFC 6455 帧头前两字节计算完整帧头长度（2..=14 字节）。
pub fn parse_ws_header_need(hdr: &[u8; 14]) -> usize {
    let masked = (hdr[1] & 0x80) != 0;
    let ext = match hdr[1] & 0x7F {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    2 + ext + usize::from(masked) * 4
}

/// 解析 RFC 6455 完整帧头中的载荷长度。
pub fn parse_ws_payload_len(hdr: &[u8; 14]) -> u64 {
    match hdr[1] & 0x7F {
        126 => u64::from(u16::from_be_bytes([hdr[2], hdr[3]])),
        127 => u64::from_be_bytes([
            hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9],
        ]),
        n => u64::from(n),
    }
}

/// 判断帧头是否表示合法的未分片 `Close` 控制帧。
pub fn is_valid_close_frame(hdr: &[u8; 14]) -> bool {
    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0F;
    opcode == 0x08 && fin && parse_ws_payload_len(hdr) <= 125
}

#[derive(Default)]
struct DeferState {
    active_sends: usize,
    peer_closing: bool,
    emitting_close: bool,
    waker: Option<Waker>,
}

struct DeferControlInner {
    state: StdMutex<DeferState>,
    created_at: Instant,
    last_read_us: AtomicU64,
}

/// 同条 WebSocket 连接读写两端共享的关闭协调器与入站读进展追踪器（无 `.await` 短锁，零丢失唤醒）。
#[derive(Clone)]
pub struct DeferCloseControl {
    inner: Arc<DeferControlInner>,
}

impl Default for DeferCloseControl {
    fn default() -> Self {
        Self {
            inner: Arc::new(DeferControlInner {
                state: StdMutex::new(DeferState::default()),
                created_at: Instant::now(),
                last_read_us: AtomicU64::new(0),
            }),
        }
    }
}

impl DeferCloseControl {
    /// 出站发送开始前调用：若已收到或正在递交被动 `Close` 则返回 `None`，否则返回 RAII 守卫。
    pub fn try_enter_send(&self) -> Option<DeferCloseGuard> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.peer_closing || state.emitting_close {
            return None;
        }
        state.active_sends = state.active_sends.saturating_add(1);
        Some(DeferCloseGuard {
            control: self.clone(),
        })
    }

    /// 对端是否已发送被动 `Close` 帧。
    pub fn is_peer_closing(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_closing
    }

    /// 记录底层流真实读入入站字节的单调时刻，防止大帧分片慢下载被误判心跳超时。
    pub fn note_read_progress(&self) {
        let us = u64::try_from(self.inner.created_at.elapsed().as_micros())
            .unwrap_or(u64::MAX)
            .max(1);
        self.inner.last_read_us.store(us, Ordering::Release);
    }

    /// 返回底层最近一次读入入站字节的单调时间戳。
    pub fn last_read_progress(&self) -> Option<Instant> {
        let us = self.inner.last_read_us.load(Ordering::Acquire);
        (us > 0).then(|| self.inner.created_at + Duration::from_micros(us))
    }

    /// 读端准备向 `tungstenite` 递交 `Close` 帧前调用：
    /// 立即置位 `peer_closing`；若仍有在途出站发送则登记 `waker` 并返回 `false`，否则置位 `emitting_close` 并返回 `true`。
    pub fn try_begin_emit_close(&self, waker: &Waker) -> bool {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.peer_closing = true;
        if state.active_sends > 0 {
            match &mut state.waker {
                Some(existing) => existing.clone_from(waker),
                None => state.waker = Some(waker.clone()),
            }
            return false;
        }
        state.emitting_close = true;
        state.waker = None;
        true
    }
}

/// 出站发送守卫：析构时扣减活跃计数，归零后立即唤醒等待递交 `Close` 的读端。
pub struct DeferCloseGuard {
    control: DeferCloseControl,
}

impl Drop for DeferCloseGuard {
    fn drop(&mut self) {
        let waker = {
            let mut state = self
                .control
                .inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.active_sends = state.active_sends.saturating_sub(1);
            if state.active_sends == 0 {
                state.waker.take()
            } else {
                None
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

enum StreamState {
    Header {
        hdr: [u8; 14],
        have: usize,
        need: usize,
    },
    BufferClose {
        buf: [u8; MAX_WS_CLOSE_FRAME_BYTES],
        len: usize,
        need: usize,
    },
    WaitClose {
        buf: [u8; MAX_WS_CLOSE_FRAME_BYTES],
        len: usize,
    },
    EmitBuf {
        buf: [u8; MAX_WS_CLOSE_FRAME_BYTES],
        pos: usize,
        len: usize,
        payload_remaining: usize,
    },
    PassthroughPayload {
        remaining: usize,
    },
}

/// 在跨分片滑动窗内定位 HTTP 升级头终止符 `\r\n\r\n` 的结束位置（位于 `chunk` 中的字节偏移）。
pub fn find_http_header_end(tail: &[u8; 3], tail_len: usize, chunk: &[u8]) -> Option<usize> {
    let mut matched = [0u8; 4];
    let mut matched_len = 0usize;
    for &b in &tail[..tail_len] {
        matched[matched_len] = b;
        matched_len += 1;
    }
    for (idx, &b) in chunk.iter().enumerate() {
        if matched_len == 4 {
            matched.copy_within(1..4, 0);
            matched[3] = b;
        } else {
            matched[matched_len] = b;
            matched_len += 1;
        }
        if matched_len == 4 && &matched == b"\r\n\r\n" {
            return Some(idx + 1);
        }
    }
    None
}

/// 包裹在异步字节流与 `WebSocketStream` 之间的轻量化被动 `Close` 延迟层。
/// 握手期间按 `\r\n\r\n` 精确截断 HTTP 升级头并将粘连的首批 WS 字节留存至 `activate()` 后解析，
/// 激活后仅在有在途发送时暂存被动 `Close` 帧。
pub struct DeferCloseStream<S> {
    inner: S,
    control: DeferCloseControl,
    active: bool,
    http_done: bool,
    http_tail: [u8; 3],
    http_tail_len: usize,
    rbuf: FrameReadBuf,
    state: StreamState,
}

impl<S> DeferCloseStream<S> {
    pub fn new(inner: S) -> Self {
        Self::with_control(inner, DeferCloseControl::default(), false)
    }

    pub fn with_control(inner: S, control: DeferCloseControl, active: bool) -> Self {
        Self {
            inner,
            control,
            active,
            http_done: active,
            http_tail: [0; 3],
            http_tail_len: 0,
            rbuf: FrameReadBuf::new(DEFER_CLOSE_READ_BUF_BYTES),
            state: StreamState::Header {
                hdr: [0; 14],
                have: 0,
                need: 2,
            },
        }
    }

    pub fn control(&self) -> DeferCloseControl {
        self.control.clone()
    }

    pub fn activate(&mut self) {
        self.active = true;
        self.http_done = true;
    }
}

fn poll_fill_exact<S: AsyncRead + Unpin>(
    inner: &mut S,
    rbuf: &mut FrameReadBuf,
    control: &DeferCloseControl,
    cx: &mut Context<'_>,
    dst: &mut [u8],
    have: &mut usize,
    wrote_any: bool,
) -> Poll<io::Result<bool>> {
    while *have < dst.len() {
        let got = rbuf.take_into(&mut dst[*have..]);
        if got > 0 {
            *have += got;
            continue;
        }
        if wrote_any {
            return Poll::Ready(Ok(false));
        }
        match rbuf.poll_refill(inner, cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(0)) => return Poll::Ready(Ok(false)),
            Poll::Ready(Ok(_)) => control.note_read_progress(),
        }
    }
    Poll::Ready(Ok(true))
}

impl<S: AsyncRead + Unpin> AsyncRead for DeferCloseStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        if !this.active {
            if !this.http_done {
                return match this.rbuf.poll_http_handshake(
                    &mut this.inner,
                    cx,
                    out,
                    &mut this.http_tail,
                    &mut this.http_tail_len,
                ) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                    Poll::Ready(Ok((n, done))) => {
                        if n > 0 {
                            this.control.note_read_progress();
                        }
                        if done {
                            this.http_done = true;
                        }
                        Poll::Ready(Ok(()))
                    }
                };
            }
            return match this.rbuf.poll_passthrough(&mut this.inner, cx, out) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Ready(Ok(n)) => {
                    if n > 0 {
                        this.control.note_read_progress();
                    }
                    Poll::Ready(Ok(()))
                }
            };
        }

        let mut wrote_any = false;
        loop {
            match this.state {
                StreamState::Header {
                    mut hdr,
                    mut have,
                    mut need,
                } => {
                    match poll_fill_exact(
                        &mut this.inner,
                        &mut this.rbuf,
                        &this.control,
                        cx,
                        &mut hdr[..need],
                        &mut have,
                        wrote_any,
                    ) {
                        Poll::Pending => {
                            this.state = StreamState::Header { hdr, have, need };
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => {
                            this.state = StreamState::Header { hdr, have, need };
                            return Poll::Ready(Err(err));
                        }
                        Poll::Ready(Ok(false)) => {
                            this.state = StreamState::Header { hdr, have, need };
                            return Poll::Ready(Ok(()));
                        }
                        Poll::Ready(Ok(true)) => {}
                    }
                    if have == 2 {
                        need = parse_ws_header_need(&hdr);
                        if need > 2 {
                            this.state = StreamState::Header { hdr, have, need };
                            continue;
                        }
                    }
                    let raw_len = parse_ws_payload_len(&hdr);
                    if is_valid_close_frame(&hdr) {
                        let payload_len = raw_len as usize;
                        let mut buf = [0u8; MAX_WS_CLOSE_FRAME_BYTES];
                        buf[..need].copy_from_slice(&hdr[..need]);
                        // 必须收齐完整 Close 载荷后再进入 WaitClose 调用 try_begin_emit_close 置位 peer_closing，
                        // 防止半截 Close 帧头提前拦截双端出站发送并挂死桥接。
                        this.state = if payload_len == 0 {
                            StreamState::WaitClose { buf, len: need }
                        } else {
                            StreamState::BufferClose {
                                buf,
                                len: need,
                                need: need + payload_len,
                            }
                        };
                        continue;
                    }
                    let mut buf = [0u8; MAX_WS_CLOSE_FRAME_BYTES];
                    buf[..need].copy_from_slice(&hdr[..need]);
                    // 非法超长帧交给 tungstenite 自行报协议错误；这里仅透传当前已读帧头与剩余载荷。
                    let payload_remaining = usize::try_from(raw_len).unwrap_or(usize::MAX);
                    this.state = StreamState::EmitBuf {
                        buf,
                        pos: 0,
                        len: need,
                        payload_remaining,
                    };
                }
                StreamState::BufferClose {
                    mut buf,
                    mut len,
                    need,
                } => {
                    match poll_fill_exact(
                        &mut this.inner,
                        &mut this.rbuf,
                        &this.control,
                        cx,
                        &mut buf[..need],
                        &mut len,
                        wrote_any,
                    ) {
                        Poll::Pending => {
                            this.state = StreamState::BufferClose { buf, len, need };
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => {
                            this.state = StreamState::BufferClose { buf, len, need };
                            return Poll::Ready(Err(err));
                        }
                        Poll::Ready(Ok(false)) => {
                            this.state = StreamState::BufferClose { buf, len, need };
                            return Poll::Ready(Ok(()));
                        }
                        Poll::Ready(Ok(true)) => {
                            this.state = StreamState::WaitClose { buf, len };
                        }
                    }
                }
                StreamState::WaitClose { buf, len } => {
                    if this.control.try_begin_emit_close(cx.waker()) {
                        this.state = StreamState::EmitBuf {
                            buf,
                            pos: 0,
                            len,
                            payload_remaining: 0,
                        };
                    } else {
                        this.state = StreamState::WaitClose { buf, len };
                        return if wrote_any {
                            Poll::Ready(Ok(()))
                        } else {
                            Poll::Pending
                        };
                    }
                }
                StreamState::EmitBuf {
                    buf,
                    mut pos,
                    len,
                    payload_remaining,
                } => {
                    let avail = &buf[pos..len];
                    let n = avail.len().min(out.remaining());
                    out.put_slice(&avail[..n]);
                    pos += n;
                    if n > 0 {
                        wrote_any = true;
                    }
                    this.state = if pos < len {
                        StreamState::EmitBuf {
                            buf,
                            pos,
                            len,
                            payload_remaining,
                        }
                    } else if payload_remaining == 0 {
                        StreamState::Header {
                            hdr: [0; 14],
                            have: 0,
                            need: 2,
                        }
                    } else {
                        StreamState::PassthroughPayload {
                            remaining: payload_remaining,
                        }
                    };
                    if out.remaining() == 0 {
                        return Poll::Ready(Ok(()));
                    }
                }
                StreamState::PassthroughPayload { mut remaining } => {
                    let got = this.rbuf.take_into_read_buf(out, remaining);
                    if got > 0 {
                        wrote_any = true;
                        remaining -= got;
                        this.state = if remaining == 0 {
                            StreamState::Header {
                                hdr: [0; 14],
                                have: 0,
                                need: 2,
                            }
                        } else {
                            StreamState::PassthroughPayload { remaining }
                        };
                        if out.remaining() == 0 {
                            return Poll::Ready(Ok(()));
                        }
                        continue;
                    }
                    if wrote_any {
                        this.state = StreamState::PassthroughPayload { remaining };
                        return Poll::Ready(Ok(()));
                    }
                    if remaining >= this.rbuf.cap() && out.remaining() >= this.rbuf.cap() {
                        let cap = remaining.min(out.remaining());
                        let slice = out.initialize_unfilled_to(cap);
                        let mut sub = ReadBuf::new(slice);
                        match Pin::new(&mut this.inner).poll_read(cx, &mut sub) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                            Poll::Ready(Ok(())) => {
                                let n = sub.filled().len();
                                if n == 0 {
                                    return Poll::Ready(Ok(()));
                                }
                                this.control.note_read_progress();
                                out.advance(n);
                                remaining -= n;
                                this.state = if remaining == 0 {
                                    StreamState::Header {
                                        hdr: [0; 14],
                                        have: 0,
                                        need: 2,
                                    }
                                } else {
                                    StreamState::PassthroughPayload { remaining }
                                };
                                return Poll::Ready(Ok(()));
                            }
                        }
                    }
                    match this.rbuf.poll_refill(&mut this.inner, cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(0)) => return Poll::Ready(Ok(())),
                        Poll::Ready(Ok(_)) => this.control.note_read_progress(),
                    }
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DeferCloseStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[path = "defer_close_tests.rs"]
mod tests;
