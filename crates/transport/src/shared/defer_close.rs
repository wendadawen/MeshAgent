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

/// RFC 6455 合法 `Close` 控制帧最大字节数（14 字节帧头 + 125 字节载荷）。
pub const MAX_WS_CLOSE_FRAME_BYTES: usize = 14 + 125;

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

/// 包裹在异步字节流与 `WebSocketStream` 之间的轻量化被动 `Close` 延迟层。
/// 握手期间保持直通，调用 `activate()` 后仅在有在途发送时暂存被动 `Close` 帧。
pub struct DeferCloseStream<S> {
    inner: S,
    control: DeferCloseControl,
    active: bool,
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
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DeferCloseStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.active || out.remaining() == 0 {
            if out.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let before = out.filled().len();
            let res = Pin::new(&mut self.inner).poll_read(cx, out);
            if matches!(res, Poll::Ready(Ok(()))) && out.filled().len() > before {
                self.control.note_read_progress();
            }
            return res;
        }

        loop {
            match self.state {
                StreamState::Header {
                    mut hdr,
                    mut have,
                    mut need,
                } => {
                    let mut sub = ReadBuf::new(&mut hdr[have..need]);
                    let before = sub.filled().len();
                    match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
                        Poll::Pending => {
                            self.state = StreamState::Header { hdr, have, need };
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(())) => {
                            let n = sub.filled().len() - before;
                            if n == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            self.control.note_read_progress();
                            have += n;
                        }
                    }
                    if have < need {
                        self.state = StreamState::Header { hdr, have, need };
                        continue;
                    }
                    if have == 2 {
                        need = parse_ws_header_need(&hdr);
                        if need > 2 {
                            self.state = StreamState::Header { hdr, have, need };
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
                        self.state = if payload_len == 0 {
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
                    self.state = StreamState::EmitBuf {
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
                    let mut sub = ReadBuf::new(&mut buf[len..need]);
                    let before = sub.filled().len();
                    match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
                        Poll::Pending => {
                            self.state = StreamState::BufferClose { buf, len, need };
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(())) => {
                            let n = sub.filled().len() - before;
                            if n == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            self.control.note_read_progress();
                            len += n;
                        }
                    }
                    self.state = if len < need {
                        StreamState::BufferClose { buf, len, need }
                    } else {
                        StreamState::WaitClose { buf, len }
                    };
                }
                StreamState::WaitClose { buf, len } => {
                    if self.control.try_begin_emit_close(cx.waker()) {
                        self.state = StreamState::EmitBuf {
                            buf,
                            pos: 0,
                            len,
                            payload_remaining: 0,
                        };
                    } else {
                        self.state = StreamState::WaitClose { buf, len };
                        return Poll::Pending;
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
                    self.state = if pos < len {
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
                    return Poll::Ready(Ok(()));
                }
                StreamState::PassthroughPayload { mut remaining } => {
                    let cap = remaining.min(out.remaining());
                    let slice = out.initialize_unfilled_to(cap);
                    let mut sub = ReadBuf::new(slice);
                    match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(())) => {
                            let n = sub.filled().len();
                            if n == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            self.control.note_read_progress();
                            out.advance(n);
                            remaining -= n;
                            self.state = if remaining == 0 {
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
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    #[tokio::test]
    async fn partial_close_frame_does_not_set_peer_closing_until_complete() {
        let (mut tx, rx) = duplex(64);
        let mut stream = DeferCloseStream::new(rx);
        stream.activate();
        let ctrl = stream.control();

        // 仅写入 Close 帧头（2 字节，声明 2 字节载荷但暂扣载荷）。
        tx.write_all(&[0x88, 0x02])
            .await
            .expect("write partial hdr");
        let mut buf = [0u8; 16];
        let res =
            tokio::time::timeout(std::time::Duration::from_millis(40), stream.read(&mut buf)).await;
        assert!(res.is_err(), "半截 Close 帧不应提前返回");
        assert!(
            !ctrl.is_peer_closing(),
            "收齐完整 Close 载荷前不得提前置位 peer_closing"
        );
        assert!(
            ctrl.try_enter_send().is_some(),
            "半截 Close 不得阻断出站发送"
        );

        // 补齐 2 字节关闭码后才置位 peer_closing 并递交完整 Close 帧。
        tx.write_all(&[0x03, 0xE8]).await.expect("write payload");
        let n = tokio::time::timeout(std::time::Duration::from_secs(1), stream.read(&mut buf))
            .await
            .expect("完整 Close 超时")
            .expect("read ok");
        assert_eq!(&buf[..n], &[0x88, 0x02, 0x03, 0xE8]);
        assert!(ctrl.is_peer_closing());
        assert!(
            ctrl.last_read_progress().is_some(),
            "读入入站字节后必须推进 last_read_progress"
        );
    }
}
