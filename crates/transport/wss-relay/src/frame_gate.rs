//! WebSocket 帧级安全门控流：在 `tokio-tungstenite` 组装完整消息之前拦截超限分片与零配额内存放大。
//!
//! - `/hub` 控制通道：限制单条消息连续分片数（默认 16），阻断 0 字节 `FIN=0` Continuation 洪水。
//! - `/link` 与 `/bridge` 数据通道：在读取数据帧载荷前按帧申请 `InflightQuota`，
//!   控制帧（Close/Ping/Pong）绕过配额直接透传，保证配额归零时既零堆增长又能秒级传播断开。

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::futures::OwnedNotified;

use crate::quota::{InflightQuota, QuotaPermit};

/// `/hub` 控制通道单条消息允许的最大分片数（含首片）。
pub(crate) const MAX_CONTROL_MESSAGE_FRAGMENTS: usize = 16;

/// 已完成帧级记账的消息令牌 FIFO 队列；随 `FrameGate` 析构自动归还所有未领令牌。
#[derive(Clone, Default)]
pub(crate) struct FrameQuotaHandle {
    completed: Arc<StdMutex<VecDeque<Option<QuotaPermit>>>>,
}

impl FrameQuotaHandle {
    fn push_completed(&self, permit: Option<QuotaPermit>) {
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(permit);
    }

    pub(crate) fn pop_completed(&self) -> Option<QuotaPermit> {
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .flatten()
    }
}

struct DataGate {
    quota: InflightQuota,
    max_message_bytes: usize,
    handle: FrameQuotaHandle,
    current_permit: Option<QuotaPermit>,
    current_msg_bytes: usize,
    current_small_bytes: usize,
    holds_large_slot: bool,
    wait_notify: Option<Pin<Box<OwnedNotified>>>,
}

impl DataGate {
    fn reset_message(&mut self) {
        self.current_msg_bytes = 0;
        self.current_small_bytes = 0;
        self.holds_large_slot = false;
    }

    fn record_frame_permit(&mut self, permit: QuotaPermit, promoted: bool, fin: bool) {
        if promoted {
            if let Some(cur) = self.current_permit.as_mut() {
                cur.mark_promoted_to_large();
                cur.merge(permit);
            } else {
                self.current_permit = Some(permit);
            }
            self.current_small_bytes = 0;
            self.holds_large_slot = true;
        } else if let Some(cur) = self.current_permit.as_mut() {
            cur.merge(permit);
        } else {
            self.current_permit = Some(permit);
        }
        if fin {
            let finished = self.current_permit.take();
            self.handle.push_completed(finished);
            self.reset_message();
        }
    }
}

enum GateMode {
    Control { max_fragments: usize },
    Data(DataGate),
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
    },
    EmitHeader {
        hdr: [u8; 14],
        pos: usize,
        len: usize,
        payload_remaining: usize,
    },
    WsPayload {
        remaining: usize,
    },
}

/// 包裹在底层异步流与 `WebSocketStream` 之间的帧级安全门控流。
pub(crate) struct FrameGate<S> {
    inner: S,
    mode: GateMode,
    max_frame_bytes: usize,
    frag_count: usize,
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
        let handle = FrameQuotaHandle::default();
        let gate = Self {
            inner,
            mode: GateMode::Data(DataGate {
                quota,
                max_message_bytes,
                handle: handle.clone(),
                current_permit: None,
                current_msg_bytes: 0,
                current_small_bytes: 0,
                holds_large_slot: false,
                wait_notify: None,
            }),
            max_frame_bytes,
            frag_count: 0,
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

    fn pull_bytes(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<usize>>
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

fn find_header_end(tail: &[u8], tail_len: usize, chunk: &[u8]) -> Option<usize> {
    let mut combined = Vec::with_capacity(tail_len + chunk.len());
    combined.extend_from_slice(&tail[..tail_len]);
    combined.extend_from_slice(chunk);
    combined
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4 - tail_len)
}

fn parse_header_need(hdr: &[u8; 14]) -> usize {
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = hdr[1] & 0x7F;
    let ext = match len7 {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    2 + ext + usize::from(masked) * 4
}

fn parse_payload_len(hdr: &[u8; 14]) -> u64 {
    match hdr[1] & 0x7F {
        126 => u64::from(u16::from_be_bytes([hdr[2], hdr[3]])),
        127 => u64::from_be_bytes([
            hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9],
        ]),
        n => u64::from(n),
    }
}

fn invalid_data(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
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
                        need = parse_header_need(&hdr);
                        if need > 2 {
                            self.state = ReadState::WsHeader { hdr, have, need };
                            continue;
                        }
                    }
                    let fin = (hdr[0] & 0x80) != 0;
                    let opcode = hdr[0] & 0x0F;
                    let raw_len = parse_payload_len(&hdr);

                    if (opcode & 0x08) != 0 {
                        if !fin || raw_len > 125 {
                            return Poll::Ready(Err(invalid_data("非法 WebSocket 控制帧")));
                        }
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: need,
                            payload_remaining: raw_len as usize,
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
                    self.in_message = !fin;

                    let frag_count = self.frag_count;
                    if fin {
                        self.frag_count = 0;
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
                            };
                        }
                        GateMode::Data(data) => {
                            let projected = data.current_msg_bytes.saturating_add(payload_len);
                            if projected > data.max_message_bytes {
                                return Poll::Ready(Err(invalid_data(
                                    "WebSocket 消息总长度超出安全上限",
                                )));
                            }
                            if payload_len == 0 {
                                if fin {
                                    let finished = data.current_permit.take();
                                    data.handle.push_completed(finished);
                                    data.reset_message();
                                }
                                self.state = ReadState::EmitHeader {
                                    hdr,
                                    pos: 0,
                                    len: need,
                                    payload_remaining: 0,
                                };
                            } else {
                                self.state = ReadState::AcquireQuota {
                                    hdr,
                                    header_len: need,
                                    payload_len,
                                    fin,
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
                } => {
                    let GateMode::Data(ref mut data) = self.mode else {
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: header_len,
                            payload_remaining: payload_len,
                        };
                        continue;
                    };
                    if let Some((permit, promoted)) = data.quota.try_acquire_frame(
                        payload_len,
                        data.current_msg_bytes,
                        data.current_small_bytes,
                        data.holds_large_slot,
                    ) {
                        data.wait_notify = None;
                        data.current_msg_bytes =
                            data.current_msg_bytes.saturating_add(permit.bytes_len());
                        if !promoted && !data.holds_large_slot {
                            data.current_small_bytes =
                                data.current_small_bytes.saturating_add(permit.small_len());
                        }
                        data.record_frame_permit(permit, promoted, fin);
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos: 0,
                            len: header_len,
                            payload_remaining: payload_len,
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
                            Poll::Pending => return Poll::Pending,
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
                } => {
                    let avail = &hdr[pos..len];
                    let n = avail.len().min(buf.remaining());
                    buf.put_slice(&avail[..n]);
                    pos += n;
                    if pos == len {
                        self.state = if payload_remaining == 0 {
                            ReadState::WsHeader {
                                hdr: [0; 14],
                                have: 0,
                                need: 2,
                            }
                        } else {
                            ReadState::WsPayload {
                                remaining: payload_remaining,
                            }
                        };
                    } else {
                        self.state = ReadState::EmitHeader {
                            hdr,
                            pos,
                            len,
                            payload_remaining,
                        };
                    }
                    return Poll::Ready(Ok(()));
                }
                ReadState::WsPayload { mut remaining } => {
                    let cap = remaining.min(buf.remaining());
                    let slice = buf.initialize_unfilled_to(cap);
                    let mut sub = ReadBuf::new(slice);
                    let n = match self.pull_bytes(cx, &mut sub) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(n)) => n,
                    };
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    buf.advance(n);
                    remaining -= n;
                    self.state = if remaining == 0 {
                        ReadState::WsHeader {
                            hdr: [0; 14],
                            have: 0,
                            need: 2,
                        }
                    } else {
                        ReadState::WsPayload { remaining }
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
