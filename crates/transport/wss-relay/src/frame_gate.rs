//! WebSocket 帧级安全门控流：在 `tokio-tungstenite` 组装完整消息之前拦截超限分片与零配额内存放大。
//!
//! - `/hub` 控制通道：限制单条消息连续分片数（默认 16），阻断 0 字节 `FIN=0` Continuation 洪水。
//! - `/link` 与 `/bridge` 数据通道：在读取数据帧载荷前按帧申请 `InflightQuota`，
//!   控制帧（Close/Ping/Pong）绕过配额直接透传，等待配额期间置位 `waiting_quota` 避免探活误杀；
//!   未完成分片消息（`FIN=0`）受进展超时与总时长上限双重封顶，严禁 `Ping`/`Pong` 续期。

#[path = "frame_gate_data.rs"]
mod data;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use mesh_transport::shared::{parse_ws_header_need, parse_ws_payload_len};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;

use crate::quota::InflightQuota;
#[cfg(test)]
use crate::quota::Promotion;
use data::{DataGate, find_header_end, invalid_data, timed_out};
pub(crate) use data::{FragmentTimeouts, FrameQuotaHandle};

/// `/hub` 控制通道单条消息允许的最大分片数（含首片）。
pub(crate) const MAX_CONTROL_MESSAGE_FRAGMENTS: usize = 16;
/// `/link` 与 `/bridge` 数据通道单条消息允许的最大分片数（64 KiB 标准分片下 36 MiB 仅需 576 片）。
pub(crate) const MAX_DATA_MESSAGE_FRAGMENTS: usize = 4096;
/// `/link` 与 `/bridge` 数据通道允许的连续 0 字节分片上限，防止空 Continuation 绕过配额空转 CPU。
pub(crate) const MAX_CONSECUTIVE_EMPTY_FRAGMENTS: usize = 16;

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
    AcquireQuota {
        hdr: [u8; 14],
        header_len: usize,
        payload_len: usize,
        fin: bool,
        waited: bool,
    },
    EmitHeader {
        hdr: [u8; 14],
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

/// 包裹在底层异步流与 `WebSocketStream` 之间的帧级安全门控流。
pub(crate) struct FrameGate<S> {
    inner: S,
    mode: GateMode,
    max_frame_bytes: usize,
    frag_count: usize,
    empty_frag_count: usize,
    in_message: bool,
    state: ReadState,
    /// 仅在 HTTP 升级首包与 WS 帧发生 TCP 粘包时暂存 `\r\n\r\n` 之后的多余字节。
    stash: Vec<u8>,
    stash_pos: usize,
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
            stash: Vec::new(),
            stash_pos: 0,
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
            stash: Vec::new(),
            stash_pos: 0,
        };
        (gate, handle)
    }

    #[cfg(test)]
    pub(crate) fn skip_handshake_for_test(mut self) -> Self {
        self.state = ReadState::WsHeader {
            hdr: [0; 14],
            have: 0,
            need: 2,
        };
        self
    }

    fn pull_bytes(&mut self, cx: &mut Context<'_>, out: &mut ReadBuf<'_>) -> Poll<io::Result<usize>>
    where
        S: AsyncRead + Unpin,
    {
        if self.stash_pos < self.stash.len() {
            let avail = &self.stash[self.stash_pos..];
            let n = avail.len().min(out.remaining());
            out.put_slice(&avail[..n]);
            self.stash_pos += n;
            if self.stash_pos == self.stash.len() {
                self.stash.clear();
                self.stash.shrink_to_fit();
                self.stash_pos = 0;
            }
            return Poll::Ready(Ok(n));
        }
        let before = out.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, out) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => Poll::Ready(Ok(out.filled().len() - before)),
        }
    }

    fn save_stash(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.stash.clear();
        self.stash.extend_from_slice(bytes);
        self.stash_pos = 0;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for FrameGate<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            let include_progress = !matches!(self.state, ReadState::AcquireQuota { .. });
            if let GateMode::Data(ref mut data) = self.mode
                && let Some(reason) = data.frag_timer.check_expired(include_progress)
            {
                data.abort_frag_timeout();
                return Poll::Ready(Err(timed_out(reason)));
            }
            match self.state {
                ReadState::HttpHandshake { tail, tail_len } => {
                    let mut tmp = [0u8; 1024];
                    let cap = tmp.len().min(buf.remaining());
                    let mut sub = ReadBuf::new(&mut tmp[..cap]);
                    let n = match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(())) => sub.filled().len(),
                    };
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    let chunk = &tmp[..n];
                    if let Some(end) = find_header_end(&tail, tail_len, chunk) {
                        buf.put_slice(&chunk[..end]);
                        self.save_stash(&chunk[end..]);
                        self.state = ReadState::WsHeader {
                            hdr: [0; 14],
                            have: 0,
                            need: 2,
                        };
                        return Poll::Ready(Ok(()));
                    }
                    buf.put_slice(chunk);
                    let mut next_tail = [0u8; 3];
                    let mut merged = [0u8; 1027];
                    merged[..tail_len].copy_from_slice(&tail[..tail_len]);
                    merged[tail_len..tail_len + n].copy_from_slice(chunk);
                    let total = tail_len + n;
                    let keep = total.min(3);
                    next_tail[..keep].copy_from_slice(&merged[total - keep..total]);
                    self.state = ReadState::HttpHandshake {
                        tail: next_tail,
                        tail_len: keep,
                    };
                    return Poll::Ready(Ok(()));
                }
                ReadState::WsHeader {
                    mut hdr,
                    mut have,
                    mut need,
                } => {
                    let mut sub = ReadBuf::new(&mut hdr[have..need]);
                    let n = match self.pull_bytes(cx, &mut sub) {
                        Poll::Pending => {
                            self.state = ReadState::WsHeader { hdr, have, need };
                            if let GateMode::Data(ref mut data) = self.mode
                                && let Poll::Ready(reason) = data.frag_timer.poll_expired(cx, true)
                            {
                                data.abort_frag_timeout();
                                return Poll::Ready(Err(timed_out(reason)));
                            }
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(n)) => n,
                    };
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    have += n;
                    if have < need {
                        self.state = ReadState::WsHeader { hdr, have, need };
                        continue;
                    }
                    if have == 2 {
                        need = parse_ws_header_need(&hdr);
                        if need > 2 {
                            self.state = ReadState::WsHeader { hdr, have, need };
                            continue;
                        }
                    }
                    let fin = (hdr[0] & 0x80) != 0;
                    let opcode = hdr[0] & 0x0F;
                    let raw_len = parse_ws_payload_len(&hdr);

                    if (opcode & 0x08) != 0 {
                        if !fin || raw_len > 125 {
                            return Poll::Ready(Err(invalid_data("非法 WebSocket 控制帧")));
                        }
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: need,
                            payload_remaining: raw_len as usize,
                            is_data: false,
                            fin: true,
                        };
                        continue;
                    }
                    if opcode > 2 {
                        return Poll::Ready(Err(invalid_data("未知 WebSocket 数据操作码")));
                    }
                    if raw_len > self.max_frame_bytes as u64 {
                        return Poll::Ready(Err(invalid_data("WebSocket 单帧长度超出安全上限")));
                    }
                    let payload_len = raw_len as usize;
                    if (opcode == 0 && !self.in_message) || (opcode != 0 && self.in_message) {
                        return Poll::Ready(Err(invalid_data("WebSocket 分片序列状态非法")));
                    }
                    self.frag_count = self.frag_count.saturating_add(1);
                    if payload_len == 0 {
                        self.empty_frag_count = self.empty_frag_count.saturating_add(1);
                    } else {
                        self.empty_frag_count = 0;
                    }
                    self.in_message = !fin;
                    let frag_count = self.frag_count;
                    let empty_frag_count = self.empty_frag_count;
                    if fin {
                        self.frag_count = 0;
                        self.empty_frag_count = 0;
                    }
                    match &mut self.mode {
                        GateMode::Control { max_fragments } => {
                            if frag_count > *max_fragments {
                                return Poll::Ready(Err(invalid_data(
                                    "控制通道单条消息分片数超出安全上限",
                                )));
                            }
                            self.state = ReadState::EmitHeader {
                                hdr,
                                pos: 0,
                                len: need,
                                payload_remaining: payload_len,
                                is_data: true,
                                fin,
                            };
                        }
                        GateMode::Data(data) => {
                            if frag_count > MAX_DATA_MESSAGE_FRAGMENTS {
                                return Poll::Ready(Err(invalid_data(
                                    "数据通道单条消息分片数超出安全上限",
                                )));
                            }
                            if empty_frag_count > MAX_CONSECUTIVE_EMPTY_FRAGMENTS {
                                return Poll::Ready(Err(invalid_data(
                                    "数据通道连续空分片数超出安全上限",
                                )));
                            }
                            let projected = data.current_msg_bytes().saturating_add(payload_len);
                            if projected > data.max_message_bytes {
                                return Poll::Ready(Err(invalid_data(
                                    "WebSocket 消息总长度超出安全上限",
                                )));
                            }
                            if !fin {
                                data.frag_timer.start_if_idle(Instant::now());
                            }
                            if payload_len == 0 {
                                if fin {
                                    let finished = data.current_permit.take();
                                    data.handle.push_completed(finished);
                                }
                                self.state = ReadState::EmitHeader {
                                    hdr,
                                    pos: 0,
                                    len: need,
                                    payload_remaining: 0,
                                    is_data: true,
                                    fin,
                                };
                            } else {
                                self.state = ReadState::AcquireQuota {
                                    hdr,
                                    header_len: need,
                                    payload_len,
                                    fin,
                                    waited: false,
                                };
                            }
                        }
                    }
                }
                ReadState::AcquireQuota {
                    hdr,
                    header_len,
                    payload_len,
                    fin,
                    waited,
                } => {
                    let GateMode::Data(ref mut data) = self.mode else {
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: header_len,
                            payload_remaining: payload_len,
                            is_data: true,
                            fin,
                        };
                        continue;
                    };
                    let (cur_bytes, cur_small, cur_medium, cur_jumbo) =
                        match data.current_permit.as_ref() {
                            Some(p) => (
                                p.bytes_len(),
                                p.small_len(),
                                p.medium_len(),
                                p.holds_jumbo(),
                            ),
                            None => (0, 0, 0, false),
                        };
                    if let Some((permit, promotion)) = data.quota.try_acquire_frame(
                        payload_len,
                        cur_bytes,
                        cur_small,
                        cur_medium,
                        cur_jumbo,
                    ) {
                        data.wait_notify = None;
                        data.set_waiting(false);
                        if waited {
                            data.frag_timer.resume_after_quota_wait(Instant::now());
                        }
                        data.record_frame_permit(permit, promotion, fin);
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: header_len,
                            payload_remaining: payload_len,
                            is_data: true,
                            fin,
                        };
                        continue;
                    }
                    if data.wait_notify.is_none() {
                        let mut n = Box::pin(data.quota.notified_owned());
                        n.as_mut().enable();
                        data.wait_notify = Some(n);
                        continue;
                    }
                    if let Some(n) = data.wait_notify.as_mut() {
                        match n.as_mut().poll(cx) {
                            Poll::Pending => {
                                data.set_waiting(true);
                                if let Poll::Ready(reason) = data.frag_timer.poll_expired(cx, false)
                                {
                                    data.abort_frag_timeout();
                                    return Poll::Ready(Err(timed_out(reason)));
                                }
                                self.state = ReadState::AcquireQuota {
                                    hdr,
                                    header_len,
                                    payload_len,
                                    fin,
                                    waited: true,
                                };
                                return Poll::Pending;
                            }
                            Poll::Ready(()) => {
                                data.wait_notify = None;
                            }
                        }
                    }
                }
                ReadState::EmitHeader {
                    hdr,
                    mut pos,
                    len,
                    payload_remaining,
                    is_data,
                    fin,
                } => {
                    let avail = &hdr[pos..len];
                    let n = avail.len().min(buf.remaining());
                    buf.put_slice(&avail[..n]);
                    pos += n;
                    self.state = if pos == len {
                        if payload_remaining == 0 {
                            if is_data
                                && fin
                                && let GateMode::Data(ref mut data) = self.mode
                            {
                                data.frag_timer.finish();
                            }
                            ReadState::WsHeader {
                                hdr: [0; 14],
                                have: 0,
                                need: 2,
                            }
                        } else {
                            ReadState::WsPayload {
                                remaining: payload_remaining,
                                is_data,
                                fin,
                            }
                        }
                    } else {
                        ReadState::EmitHeader {
                            hdr,
                            pos,
                            len,
                            payload_remaining,
                            is_data,
                            fin,
                        }
                    };
                    return Poll::Ready(Ok(()));
                }
                ReadState::WsPayload {
                    mut remaining,
                    is_data,
                    fin,
                } => {
                    let cap = remaining.min(buf.remaining());
                    let slice = buf.initialize_unfilled_to(cap);
                    let mut sub = ReadBuf::new(slice);
                    let n = match self.pull_bytes(cx, &mut sub) {
                        Poll::Pending => {
                            if let GateMode::Data(ref mut data) = self.mode
                                && let Poll::Ready(reason) = data.frag_timer.poll_expired(cx, true)
                            {
                                data.abort_frag_timeout();
                                return Poll::Ready(Err(timed_out(reason)));
                            }
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(n)) => n,
                    };
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    if is_data && let GateMode::Data(ref mut data) = self.mode {
                        data.frag_timer.record_progress(Instant::now());
                    }
                    buf.advance(n);
                    remaining -= n;
                    self.state = if remaining == 0 {
                        if is_data
                            && fin
                            && let GateMode::Data(ref mut data) = self.mode
                        {
                            data.frag_timer.finish();
                        }
                        ReadState::WsHeader {
                            hdr: [0; 14],
                            have: 0,
                            need: 2,
                        }
                    } else {
                        ReadState::WsPayload {
                            remaining,
                            is_data,
                            fin,
                        }
                    };
                    return Poll::Ready(Ok(()));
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
