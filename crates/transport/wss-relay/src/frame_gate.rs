//! WebSocket 帧级安全门控流：在 `tokio-tungstenite` 组装完整消息之前拦截超限分片与零配额内存放大。
//!
//! - `/hub` 控制通道：限制单条消息连续分片数（默认 16），阻断 0 字节 `FIN=0` Continuation 洪水。
//! - `/link` 与 `/bridge` 数据通道：在读取数据帧载荷前按帧申请 `InflightQuota`，
//!   控制帧（Close/Ping/Pong）绕过配额直接透传，等待配额期间置位 `waiting_quota` 避免探活误杀；
//!   未完成分片消息（`FIN=0`）受进展超时与总时长上限双重封顶，严禁 `Ping`/`Pong` 续期。

#[path = "frame_gate_data.rs"]
mod data;

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use mesh_transport::shared::{
    FrameReadBuf, MAX_WS_CLOSE_FRAME_BYTES, parse_ws_header_need, parse_ws_payload_len,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;

use crate::quota::InflightQuota;
#[cfg(test)]
use crate::quota::Promotion;
use data::{DataGate, invalid_data, timed_out};
pub(crate) use data::{FragmentTimeouts, FrameQuotaHandle};

/// `/hub` 控制通道单条消息允许的最大分片数（含首片）。
pub(crate) const MAX_CONTROL_MESSAGE_FRAGMENTS: usize = 16;
/// `/link` 与 `/bridge` 数据通道单条消息允许的最大分片数（64 KiB 标准分片下 36 MiB 仅需 576 片）。
pub(crate) const MAX_DATA_MESSAGE_FRAGMENTS: usize = 4096;
/// `/link` 与 `/bridge` 数据通道允许的连续 0 字节分片上限，防止空 Continuation 绕过配额空转 CPU。
pub(crate) const MAX_CONSECUTIVE_EMPTY_FRAGMENTS: usize = 16;
/// 握手完成后的批量入站读缓冲大小（8 KiB）：单次 `poll_read` 可连续解析拼接多个就绪帧。
const FRAME_GATE_READ_BUF_BYTES: usize = 8 * 1024;

enum GateMode {
    Control { max_fragments: usize },
    Data(Box<DataGate>),
}

enum ReadState {
    HttpHandshake {
        tail: [u8; 3],
        tail_len: usize,
    },
    WsHeader {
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
    AcquireQuota {
        hdr: [u8; 14],
        header_len: usize,
        payload_len: usize,
        fin: bool,
        waited: bool,
    },
    EmitBuf {
        buf: [u8; MAX_WS_CLOSE_FRAME_BYTES],
        pos: usize,
        len: usize,
        payload_remaining: usize,
        is_data: bool,
        fin: bool,
    },
    WsPayload {
        remaining: usize,
        is_data: bool,
        fin: bool,
    },
}

fn emit_header_state(
    hdr: &[u8; 14],
    len: usize,
    payload_remaining: usize,
    is_data: bool,
    fin: bool,
) -> ReadState {
    let mut buf = [0u8; MAX_WS_CLOSE_FRAME_BYTES];
    buf[..len].copy_from_slice(&hdr[..len]);
    ReadState::EmitBuf {
        buf,
        pos: 0,
        len,
        payload_remaining,
        is_data,
        fin,
    }
}

fn ws_header_state() -> ReadState {
    ReadState::WsHeader {
        hdr: [0; 14],
        have: 0,
        need: 2,
    }
}

/// 包裹在底层异步流与 `WebSocketStream` 之间的帧级安全门控流（数据通道内置被动 `Close` 延迟递交与批量读缓冲）。
pub(crate) struct FrameGate<S> {
    inner: S,
    mode: GateMode,
    max_frame_bytes: usize,
    frag_count: usize,
    empty_frag_count: usize,
    in_message: bool,
    state: ReadState,
    rbuf: FrameReadBuf,
}

impl<S> FrameGate<S> {
    pub(crate) fn control(inner: S, max_frame_bytes: usize, max_fragments: usize) -> Self {
        Self {
            inner,
            mode: GateMode::Control { max_fragments },
            max_frame_bytes,
            frag_count: 0,
            empty_frag_count: 0,
            in_message: false,
            state: ReadState::HttpHandshake {
                tail: [0; 3],
                tail_len: 0,
            },
            rbuf: FrameReadBuf::new(FRAME_GATE_READ_BUF_BYTES),
        }
    }

    pub(crate) fn data(
        inner: S,
        quota: InflightQuota,
        max_frame_bytes: usize,
        max_message_bytes: usize,
    ) -> (Self, FrameQuotaHandle) {
        Self::data_with_timeouts(
            inner,
            quota,
            max_frame_bytes,
            max_message_bytes,
            FragmentTimeouts::default(),
        )
    }

    pub(crate) fn data_with_timeouts(
        inner: S,
        quota: InflightQuota,
        max_frame_bytes: usize,
        max_message_bytes: usize,
        timeouts: FragmentTimeouts,
    ) -> (Self, FrameQuotaHandle) {
        let handle = FrameQuotaHandle::default();
        let gate = Self {
            inner,
            mode: GateMode::Data(Box::new(DataGate::new(
                quota,
                max_message_bytes,
                handle.clone(),
                timeouts,
            ))),
            max_frame_bytes,
            frag_count: 0,
            empty_frag_count: 0,
            in_message: false,
            state: ReadState::HttpHandshake {
                tail: [0; 3],
                tail_len: 0,
            },
            rbuf: FrameReadBuf::new(FRAME_GATE_READ_BUF_BYTES),
        };
        (gate, handle)
    }

    #[cfg(test)]
    pub(crate) fn skip_handshake_for_test(mut self) -> Self {
        self.state = ws_header_state();
        self
    }

    /// 校验完整 WS 帧头并计算下一状态（含控制帧延迟关闭、分片计数与数据帧预检）。
    fn classify_header(&mut self, hdr: [u8; 14], len: usize) -> io::Result<ReadState> {
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0F;
        let raw_len = parse_ws_payload_len(&hdr);
        if (opcode & 0x08) != 0 {
            if !fin || raw_len > 125 {
                return Err(invalid_data("非法 WebSocket 控制帧"));
            }
            if opcode == 0x08 && matches!(self.mode, GateMode::Data(_)) {
                let payload_len = raw_len as usize;
                let mut buf = [0u8; MAX_WS_CLOSE_FRAME_BYTES];
                buf[..len].copy_from_slice(&hdr[..len]);
                return Ok(if payload_len == 0 {
                    ReadState::WaitClose { buf, len }
                } else {
                    ReadState::BufferClose {
                        buf,
                        len,
                        need: len + payload_len,
                    }
                });
            }
            return Ok(emit_header_state(&hdr, len, raw_len as usize, false, true));
        }
        if opcode > 2 {
            return Err(invalid_data("未知 WebSocket 数据操作码"));
        }
        if raw_len > self.max_frame_bytes as u64 {
            return Err(invalid_data("WebSocket 单帧长度超出安全上限"));
        }
        let payload_len = raw_len as usize;
        if (opcode == 0 && !self.in_message) || (opcode != 0 && self.in_message) {
            return Err(invalid_data("WebSocket 分片序列状态非法"));
        }
        self.frag_count = self.frag_count.saturating_add(1);
        self.empty_frag_count = if payload_len == 0 {
            self.empty_frag_count.saturating_add(1)
        } else {
            0
        };
        self.in_message = !fin;
        let (frag_count, empty_frag_count) = (self.frag_count, self.empty_frag_count);
        if fin {
            self.frag_count = 0;
            self.empty_frag_count = 0;
        }
        match &mut self.mode {
            GateMode::Control { max_fragments } => {
                if frag_count > *max_fragments {
                    return Err(invalid_data("控制通道单条消息分片数超出安全上限"));
                }
                Ok(emit_header_state(&hdr, len, payload_len, true, fin))
            }
            GateMode::Data(data) => {
                let need_quota = data.prepare_data_frame(
                    frag_count,
                    empty_frag_count,
                    payload_len,
                    fin,
                    MAX_DATA_MESSAGE_FRAGMENTS,
                    MAX_CONSECUTIVE_EMPTY_FRAGMENTS,
                )?;
                Ok(if need_quota {
                    ReadState::AcquireQuota {
                        hdr,
                        header_len: len,
                        payload_len,
                        fin,
                        waited: false,
                    }
                } else {
                    emit_header_state(&hdr, len, 0, true, fin)
                })
            }
        }
    }
}

fn finish_data_frame(mode: &mut GateMode, is_data: bool, fin: bool) {
    if is_data
        && fin
        && let GateMode::Data(data) = mode
    {
        data.frag_timer.finish();
    }
}

fn check_frag_pending(mode: &mut GateMode, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    if let GateMode::Data(data) = mode
        && let Poll::Ready(reason) = data.frag_timer.poll_expired(cx, true)
    {
        data.abort_frag_timeout();
        return Poll::Ready(Err(timed_out(reason)));
    }
    Poll::Pending
}

fn poll_fill_exact<S: AsyncRead + Unpin>(
    inner: &mut S,
    rbuf: &mut FrameReadBuf,
    mode: &mut GateMode,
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
            Poll::Pending => {
                if let Poll::Ready(Err(err)) = check_frag_pending(mode, cx) {
                    return Poll::Ready(Err(err));
                }
                return Poll::Pending;
            }
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(0)) => return Poll::Ready(Ok(false)),
            Poll::Ready(Ok(_)) => {
                if let GateMode::Data(data) = mode {
                    data.handle.note_read_progress();
                }
            }
        }
    }
    Poll::Ready(Ok(true))
}

impl<S: AsyncRead + Unpin> AsyncRead for FrameGate<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        let mut wrote_any = false;
        loop {
            let include_progress = !matches!(this.state, ReadState::AcquireQuota { .. });
            if let GateMode::Data(ref mut data) = this.mode
                && let Some(reason) = data.frag_timer.check_expired(include_progress)
            {
                data.abort_frag_timeout();
                return Poll::Ready(Err(timed_out(reason)));
            }
            match &mut this.state {
                ReadState::HttpHandshake { tail, tail_len } => {
                    return match this.rbuf.poll_http_handshake(
                        &mut this.inner,
                        cx,
                        buf,
                        tail,
                        tail_len,
                    ) {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                        Poll::Ready(Ok((n, done))) => {
                            if n > 0
                                && let GateMode::Data(ref data) = this.mode
                            {
                                data.handle.note_read_progress();
                            }
                            if done {
                                this.state = ws_header_state();
                            }
                            Poll::Ready(Ok(()))
                        }
                    };
                }
                ReadState::WsHeader { hdr, have, need } => {
                    match poll_fill_exact(
                        &mut this.inner,
                        &mut this.rbuf,
                        &mut this.mode,
                        cx,
                        &mut hdr[..*need],
                        have,
                        wrote_any,
                    ) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(false)) => return Poll::Ready(Ok(())),
                        Poll::Ready(Ok(true)) => {}
                    }
                    if *have == 2 {
                        let full_need = parse_ws_header_need(hdr);
                        if full_need > 2 {
                            *need = full_need;
                            continue;
                        }
                    }
                    let (hdr, len) = (*hdr, *need);
                    match this.classify_header(hdr, len) {
                        Ok(next) => this.state = next,
                        Err(err) => return Poll::Ready(Err(err)),
                    }
                }
                ReadState::BufferClose {
                    buf: close_buf,
                    len,
                    need,
                } => {
                    match poll_fill_exact(
                        &mut this.inner,
                        &mut this.rbuf,
                        &mut this.mode,
                        cx,
                        &mut close_buf[..*need],
                        len,
                        wrote_any,
                    ) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(false)) => return Poll::Ready(Ok(())),
                        Poll::Ready(Ok(true)) => {
                            let (buf_copy, len_copy) = (*close_buf, *len);
                            this.state = ReadState::WaitClose {
                                buf: buf_copy,
                                len: len_copy,
                            };
                        }
                    }
                }
                ReadState::WaitClose {
                    buf: close_buf,
                    len,
                } => {
                    let ready = match &mut this.mode {
                        GateMode::Data(data) => data.handle.try_begin_emit_close(cx.waker()),
                        GateMode::Control { .. } => true,
                    };
                    if ready {
                        let (buf_copy, len_copy) = (*close_buf, *len);
                        this.state = ReadState::EmitBuf {
                            buf: buf_copy,
                            pos: 0,
                            len: len_copy,
                            payload_remaining: 0,
                            is_data: false,
                            fin: true,
                        };
                    } else {
                        if wrote_any {
                            return Poll::Ready(Ok(()));
                        }
                        return check_frag_pending(&mut this.mode, cx);
                    }
                }
                ReadState::AcquireQuota {
                    hdr,
                    header_len,
                    payload_len,
                    fin,
                    waited,
                } => {
                    let (hdr_copy, hlen, plen, is_fin) = (*hdr, *header_len, *payload_len, *fin);
                    let GateMode::Data(ref mut data) = this.mode else {
                        this.state = emit_header_state(&hdr_copy, hlen, plen, true, is_fin);
                        continue;
                    };
                    match data.poll_acquire_quota(cx, plen, is_fin, waited, wrote_any) {
                        Poll::Ready(Ok(true)) => {
                            this.state = emit_header_state(&hdr_copy, hlen, plen, true, is_fin);
                        }
                        Poll::Ready(Ok(false)) => return Poll::Ready(Ok(())),
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    }
                }
                ReadState::EmitBuf {
                    buf: emit_buf,
                    pos,
                    len,
                    payload_remaining,
                    is_data,
                    fin,
                } => {
                    let avail = &emit_buf[*pos..*len];
                    let n = avail.len().min(buf.remaining());
                    buf.put_slice(&avail[..n]);
                    *pos += n;
                    wrote_any |= n > 0;
                    if *pos == *len {
                        let (rem, is_d, is_f) = (*payload_remaining, *is_data, *fin);
                        this.state = if rem == 0 {
                            finish_data_frame(&mut this.mode, is_d, is_f);
                            ws_header_state()
                        } else {
                            ReadState::WsPayload {
                                remaining: rem,
                                is_data: is_d,
                                fin: is_f,
                            }
                        };
                    }
                    if buf.remaining() == 0 {
                        return Poll::Ready(Ok(()));
                    }
                }
                ReadState::WsPayload {
                    remaining,
                    is_data,
                    fin,
                } => {
                    let (is_d, is_f) = (*is_data, *fin);
                    let got = this.rbuf.take_into_read_buf(buf, *remaining);
                    if got > 0 {
                        wrote_any = true;
                        if is_d && let GateMode::Data(ref mut data) = this.mode {
                            data.frag_timer.record_progress(Instant::now());
                        }
                        *remaining -= got;
                        if *remaining == 0 {
                            finish_data_frame(&mut this.mode, is_d, is_f);
                            this.state = ws_header_state();
                        }
                        if buf.remaining() == 0 {
                            return Poll::Ready(Ok(()));
                        }
                        continue;
                    }
                    if wrote_any {
                        return Poll::Ready(Ok(()));
                    }
                    if *remaining >= this.rbuf.cap() && buf.remaining() >= this.rbuf.cap() {
                        let cap = (*remaining).min(buf.remaining());
                        let mut sub = ReadBuf::new(buf.initialize_unfilled_to(cap));
                        return match Pin::new(&mut this.inner).poll_read(cx, &mut sub) {
                            Poll::Pending => check_frag_pending(&mut this.mode, cx),
                            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                            Poll::Ready(Ok(())) => {
                                let n = sub.filled().len();
                                if n > 0 {
                                    if let GateMode::Data(ref mut data) = this.mode {
                                        data.handle.note_read_progress();
                                        if is_d {
                                            data.frag_timer.record_progress(Instant::now());
                                        }
                                    }
                                    buf.advance(n);
                                    *remaining -= n;
                                    if *remaining == 0 {
                                        finish_data_frame(&mut this.mode, is_d, is_f);
                                        this.state = ws_header_state();
                                    }
                                }
                                Poll::Ready(Ok(()))
                            }
                        };
                    }
                    match this.rbuf.poll_refill(&mut this.inner, cx) {
                        Poll::Pending => return check_frag_pending(&mut this.mode, cx),
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(0)) => return Poll::Ready(Ok(())),
                        Poll::Ready(Ok(_)) => {
                            if let GateMode::Data(ref data) = this.mode {
                                data.handle.note_read_progress();
                            }
                        }
                    }
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for FrameGate<S> {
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
#[path = "frame_gate_tests.rs"]
mod tests;
