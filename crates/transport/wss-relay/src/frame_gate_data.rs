//! 数据通道帧级配额句柄、层级记账与分片消息重组超时控制。

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use mesh_transport::shared::{DeferCloseControl, WS_MESSAGE_TIMEOUT, WS_WRITE_TIMEOUT};
use tokio::sync::futures::OwnedNotified;
use tokio::time::{Instant, Sleep};

use crate::quota::{InflightQuota, Promotion, QuotaPermit};

/// 分片消息（`FIN=0`）重组超时配置：进展超时仅在收到实际数据载荷字节时续期，总时长上限绝不续期。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FragmentTimeouts {
    pub(crate) progress: Duration,
    pub(crate) total: Duration,
}

impl Default for FragmentTimeouts {
    fn default() -> Self {
        Self {
            progress: WS_WRITE_TIMEOUT,
            total: WS_MESSAGE_TIMEOUT,
        }
    }
}

pub(super) struct FragTimer {
    timeouts: FragmentTimeouts,
    total_deadline: Option<Instant>,
    progress_deadline: Option<Instant>,
    sleep: Option<Pin<Box<Sleep>>>,
    sleep_target: Option<Instant>,
}

impl FragTimer {
    pub(super) fn new(timeouts: FragmentTimeouts) -> Self {
        Self {
            timeouts,
            total_deadline: None,
            progress_deadline: None,
            sleep: None,
            sleep_target: None,
        }
    }

    /// 收到多片消息首帧（`FIN=0`，含 0 字节首片）时启动计时；已在重组中时绝不续期。
    pub(super) fn start_if_idle(&mut self, now: Instant) {
        if self.total_deadline.is_some() {
            return;
        }
        let total = now + self.timeouts.total;
        let progress = (now + self.timeouts.progress).min(total);
        self.total_deadline = Some(total);
        self.progress_deadline = Some(progress);
    }

    /// 仅在读取到实际数据分片载荷字节（`n > 0`）时续期进展超时，总时长上限保持不变。
    pub(super) fn record_progress(&mut self, now: Instant) {
        if let Some(total) = self.total_deadline {
            self.progress_deadline = Some((now + self.timeouts.progress).min(total));
        }
    }

    /// 配额等待实际阻塞并获准后补给一个新的进展窗口（仍受 `total_deadline` 绝对封顶），
    /// 避免中继自身配额拥塞误杀健康发送端。
    pub(super) fn resume_after_quota_wait(&mut self, now: Instant) {
        if let Some(total) = self.total_deadline {
            self.progress_deadline = Some((now + self.timeouts.progress).min(total));
        }
    }

    pub(super) fn finish(&mut self) {
        self.total_deadline = None;
        self.progress_deadline = None;
        self.sleep = None;
        self.sleep_target = None;
    }

    fn active_target(&self, include_progress: bool) -> Option<(Instant, &'static str)> {
        let total = self.total_deadline?;
        if include_progress
            && let Some(progress) = self.progress_deadline
            && progress < total
        {
            return Some((progress, "WebSocket 分片消息重组无进展超时"));
        }
        Some((total, "WebSocket 分片消息重组总时长超时"))
    }

    pub(super) fn check_expired(&self, include_progress: bool) -> Option<&'static str> {
        let (target, reason) = self.active_target(include_progress)?;
        (Instant::now() >= target).then_some(reason)
    }

    pub(super) fn poll_expired(
        &mut self,
        cx: &mut Context<'_>,
        include_progress: bool,
    ) -> Poll<&'static str> {
        let Some((target, reason)) = self.active_target(include_progress) else {
            return Poll::Pending;
        };
        if Instant::now() >= target {
            return Poll::Ready(reason);
        }
        if self.sleep_target != Some(target) {
            if let Some(sleep) = self.sleep.as_mut() {
                sleep.as_mut().reset(target);
            } else {
                self.sleep = Some(Box::pin(tokio::time::sleep_until(target)));
            }
            self.sleep_target = Some(target);
        }
        if let Some(sleep) = self.sleep.as_mut()
            && sleep.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(reason);
        }
        Poll::Pending
    }
}

/// 已完成帧级记账的消息令牌 FIFO 队列、等待配额状态与被动 `Close` 协调句柄。
#[derive(Clone, Default)]
pub(crate) struct FrameQuotaHandle {
    completed: Arc<StdMutex<VecDeque<Option<QuotaPermit>>>>,
    waiting_quota: Arc<AtomicBool>,
    defer_close: DeferCloseControl,
}

impl FrameQuotaHandle {
    pub(super) fn push_completed(&self, permit: Option<QuotaPermit>) {
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(permit);
    }

    pub(super) fn clear_completed(&self) {
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn pop_completed(&self) -> Option<QuotaPermit> {
        self.completed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .flatten()
    }

    pub(crate) fn is_waiting_quota(&self) -> bool {
        self.waiting_quota.load(Ordering::Acquire)
    }

    pub(crate) fn defer_close(&self) -> DeferCloseControl {
        self.defer_close.clone()
    }

    pub(super) fn try_begin_emit_close(&self, waker: &std::task::Waker) -> bool {
        self.defer_close.try_begin_emit_close(waker)
    }

    pub(super) fn note_read_progress(&self) {
        self.defer_close.note_read_progress();
    }
}

pub(super) struct DataGate {
    pub(super) quota: InflightQuota,
    pub(super) max_message_bytes: usize,
    pub(super) handle: FrameQuotaHandle,
    /// 单一真源：当前在途消息已计账字节与层级（小/中/巨）一律从 `current_permit` 读取，杜绝镜像状态漂移泄漏。
    pub(super) current_permit: Option<QuotaPermit>,
    pub(super) wait_notify: Option<Pin<Box<OwnedNotified>>>,
    pub(super) frag_timer: FragTimer,
}

impl Drop for DataGate {
    fn drop(&mut self) {
        self.handle.waiting_quota.store(false, Ordering::Release);
    }
}

impl DataGate {
    pub(super) fn new(
        quota: InflightQuota,
        max_message_bytes: usize,
        handle: FrameQuotaHandle,
        timeouts: FragmentTimeouts,
    ) -> Self {
        Self {
            quota,
            max_message_bytes,
            handle,
            current_permit: None,
            wait_notify: None,
            frag_timer: FragTimer::new(timeouts),
        }
    }

    pub(super) fn current_msg_bytes(&self) -> usize {
        self.current_permit
            .as_ref()
            .map_or(0, QuotaPermit::bytes_len)
    }

    pub(super) fn set_waiting(&self, waiting: bool) {
        self.handle.waiting_quota.store(waiting, Ordering::Release);
    }

    pub(super) fn record_frame_permit(
        &mut self,
        permit: QuotaPermit,
        promotion: Promotion,
        fin: bool,
    ) {
        match promotion {
            Promotion::None => {}
            Promotion::ToMedium => {
                if let Some(cur) = self.current_permit.as_mut() {
                    cur.mark_promoted_to_medium();
                }
            }
            Promotion::ToJumbo => {
                if let Some(cur) = self.current_permit.as_mut() {
                    cur.mark_promoted_to_jumbo();
                }
            }
        }
        if let Some(cur) = self.current_permit.as_mut() {
            cur.merge(permit);
        } else {
            self.current_permit = Some(permit);
        }
        if fin {
            let finished = self.current_permit.take();
            self.handle.push_completed(finished);
        }
    }

    /// 分片重组超时时立即清理等待态、归还 `current_permit`（含巨型槽位）与未弹出令牌，确保零延迟释放。
    pub(super) fn abort_frag_timeout(&mut self) {
        self.wait_notify = None;
        self.set_waiting(false);
        self.current_permit = None;
        self.handle.clear_completed();
        self.frag_timer.finish();
    }

    /// 校验数据帧分片与总长度上限，启动分片计时器；返回 `true` 表示需进入配额申请，`false` 表示 0 字节帧可直接发射。
    pub(super) fn prepare_data_frame(
        &mut self,
        frag_count: usize,
        empty_frag_count: usize,
        payload_len: usize,
        fin: bool,
        max_frags: usize,
        max_empty_frags: usize,
    ) -> io::Result<bool> {
        if frag_count > max_frags {
            return Err(invalid_data("数据通道单条消息分片数超出安全上限"));
        }
        if empty_frag_count > max_empty_frags {
            return Err(invalid_data("数据通道连续空分片数超出安全上限"));
        }
        let projected = self.current_msg_bytes().saturating_add(payload_len);
        if projected > self.max_message_bytes {
            return Err(invalid_data("WebSocket 消息总长度超出安全上限"));
        }
        if !fin {
            self.frag_timer.start_if_idle(Instant::now());
        }
        if payload_len == 0 {
            if fin {
                let finished = self.current_permit.take();
                self.handle.push_completed(finished);
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// 尝试为当前数据帧申请配额；若已写出前置帧（`wrote_any`）且暂时无配额，返回 `Ready(Ok(false))` 让外层先交付已写字节。
    pub(super) fn poll_acquire_quota(
        &mut self,
        cx: &mut Context<'_>,
        payload_len: usize,
        fin: bool,
        waited: &mut bool,
        wrote_any: bool,
    ) -> Poll<io::Result<bool>> {
        loop {
            let (cur_bytes, cur_small, cur_medium, cur_jumbo) = match self.current_permit.as_ref() {
                Some(p) => (
                    p.bytes_len(),
                    p.small_len(),
                    p.medium_len(),
                    p.holds_jumbo(),
                ),
                None => (0, 0, 0, false),
            };
            if let Some((permit, promotion)) = self.quota.try_acquire_frame(
                payload_len,
                cur_bytes,
                cur_small,
                cur_medium,
                cur_jumbo,
            ) {
                self.wait_notify = None;
                self.set_waiting(false);
                if *waited {
                    self.frag_timer.resume_after_quota_wait(Instant::now());
                }
                self.record_frame_permit(permit, promotion, fin);
                return Poll::Ready(Ok(true));
            }
            if wrote_any {
                return Poll::Ready(Ok(false));
            }
            if self.wait_notify.is_none() {
                let mut n = Box::pin(self.quota.notified_owned());
                n.as_mut().enable();
                self.wait_notify = Some(n);
                continue;
            }
            if let Some(n) = self.wait_notify.as_mut() {
                match n.as_mut().poll(cx) {
                    Poll::Pending => {
                        self.set_waiting(true);
                        if let Poll::Ready(reason) = self.frag_timer.poll_expired(cx, false) {
                            self.abort_frag_timeout();
                            return Poll::Ready(Err(timed_out(reason)));
                        }
                        *waited = true;
                        return Poll::Pending;
                    }
                    Poll::Ready(()) => {
                        self.wait_notify = None;
                    }
                }
            }
        }
    }
}

pub(super) fn invalid_data(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub(super) fn timed_out(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, msg)
}

#[cfg(test)]
#[path = "frame_gate_frag_tests.rs"]
mod frag_tests;
