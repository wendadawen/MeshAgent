//! 中继桥接无囤积在途字节配额池。
//!
//! - 全局共享 `available` 字节池与 `Notify`：等待大帧配额时绝不预扣或锁定剩余字节，
//!   彻底消除 `Semaphore` 严格 FIFO 引发的全中继小帧 HoL 队头阻塞。
//! - RAII `QuotaPermit` 在正常完成、对端断开或任务取消释放时自动归还字节并唤醒所有等待者，确保零泄漏。

use std::sync::{Arc, Mutex as StdMutex};

use mesh_transport::shared::MAX_WS_MESSAGE_BYTES;
use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;

/// 全进程默认在途字节上限（64 MiB）与单桥单方向预读反压上限（1 MiB）。
pub(crate) const DEFAULT_GLOBAL_INFLIGHT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_DIR_INFLIGHT_BYTES: usize = 1024 * 1024;

struct QuotaInner {
    available: usize,
    /// 非大图/小消息池已占用字节（仅在 `large_reserve > 0` 时启用，确保大消息独占预留区零死锁）。
    small_used: usize,
    /// 是否已有 1 条超过 `dir_limit` 的大消息正在帧级重组（最多 1 条，杜绝多条 36 MiB 互相等待死锁）。
    large_holder: bool,
}

struct QuotaCore {
    inner: StdMutex<QuotaInner>,
    notify: Arc<Notify>,
}

/// 全局在途字节配额持有令牌：释放时归还字节并通知全部等待者，保证取消或断开零泄漏。
pub(crate) struct QuotaPermit {
    core: Arc<QuotaCore>,
    bytes: usize,
    small_bytes: usize,
    holds_large_slot: bool,
}

impl QuotaPermit {
    /// 将同条消息的后续分片令牌并入当前消息令牌，保持一次释放归还全部字节与大消息槽位。
    pub(crate) fn merge(&mut self, mut other: QuotaPermit) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.small_bytes = self.small_bytes.saturating_add(other.small_bytes);
        self.holds_large_slot |= other.holds_large_slot;
        other.bytes = 0;
        other.small_bytes = 0;
        other.holds_large_slot = false;
    }

    /// 晋升为大消息槽位时将已计入小消息池的旧字节清零（调用方需已在锁内扣减 `small_used`）。
    pub(crate) fn mark_promoted_to_large(&mut self) {
        self.small_bytes = 0;
        self.holds_large_slot = true;
    }

    pub(crate) fn bytes_len(&self) -> usize {
        self.bytes
    }

    pub(crate) fn small_len(&self) -> usize {
        self.small_bytes
    }
}

impl Drop for QuotaPermit {
    fn drop(&mut self) {
        if self.bytes == 0 && self.small_bytes == 0 && !self.holds_large_slot {
            return;
        }
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.available = inner.available.saturating_add(self.bytes);
        inner.small_used = inner.small_used.saturating_sub(self.small_bytes);
        if self.holds_large_slot {
            inner.large_holder = false;
        }
        drop(inner);
        self.core.notify.notify_waiters();
    }
}

/// 中继桥接在途字节配额：无囤积全局配额池配合单方向反压阈值与大消息预留槽，兼顾内存封顶、零死锁与小帧直通。
#[derive(Clone)]
pub(crate) struct InflightQuota {
    core: Arc<QuotaCore>,
    global_limit: usize,
    dir_limit: usize,
    /// 大于 0 时，保留该字节数专供单条超 `dir_limit` 的大消息重组，小消息池上限为 `global_limit - large_reserve`。
    large_reserve: usize,
}

impl Default for InflightQuota {
    fn default() -> Self {
        Self::new(DEFAULT_GLOBAL_INFLIGHT_BYTES, DEFAULT_DIR_INFLIGHT_BYTES)
    }
}

impl InflightQuota {
    pub(crate) fn new(global_limit: usize, dir_limit: usize) -> Self {
        let global_limit = global_limit.max(1);
        let dir_limit = dir_limit.max(1);
        let large_reserve = if global_limit > MAX_WS_MESSAGE_BYTES {
            MAX_WS_MESSAGE_BYTES
        } else {
            0
        };
        Self {
            core: Arc::new(QuotaCore {
                inner: StdMutex::new(QuotaInner {
                    available: global_limit,
                    small_used: 0,
                    large_holder: false,
                }),
                notify: Arc::new(Notify::new()),
            }),
            global_limit,
            dir_limit,
            large_reserve,
        }
    }

    pub(crate) fn dir_limit(&self) -> usize {
        self.dir_limit
    }

    /// 单条合法大消息按 `min(len, global_limit)` 计费，既阻止超额并发又不因单帧超限死锁。
    pub(crate) fn permit_cost(&self, bytes: usize) -> usize {
        bytes.clamp(1, self.global_limit)
    }

    pub(crate) fn notified_owned(&self) -> OwnedNotified {
        Arc::clone(&self.core.notify).notified_owned()
    }

    pub(crate) fn available(&self) -> usize {
        self.core
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available
    }

    pub(crate) fn try_acquire(&self, bytes: usize) -> Option<QuotaPermit> {
        self.try_acquire_cost(self.permit_cost(bytes))
    }

    /// 帧级配额申请：小帧/小消息走小消息池（不阻塞大消息预留区），跨 `dir_limit` 时原子晋升独占大消息槽。
    /// 返回 `(permit, promoted)`；`promoted == true` 表示调用方应同步调用 `current_permit.mark_promoted_to_large()`。
    pub(crate) fn try_acquire_frame(
        &self,
        frame_bytes: usize,
        prev_msg_bytes: usize,
        prev_small_bytes: usize,
        holds_large_slot: bool,
    ) -> Option<(QuotaPermit, bool)> {
        let cost = self.permit_cost(frame_bytes);
        if self.large_reserve == 0 {
            return self.try_acquire_cost(cost).map(|p| (p, false));
        }
        let small_limit = self.global_limit - self.large_reserve;
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.available < cost {
            return None;
        }
        if holds_large_slot {
            inner.available -= cost;
            return Some((
                QuotaPermit {
                    core: Arc::clone(&self.core),
                    bytes: cost,
                    small_bytes: 0,
                    holds_large_slot: false,
                },
                false,
            ));
        }
        let projected = prev_msg_bytes.saturating_add(cost);
        if projected <= self.dir_limit {
            if inner.small_used.saturating_add(cost) > small_limit {
                return None;
            }
            inner.available -= cost;
            inner.small_used = inner.small_used.saturating_add(cost);
            Some((
                QuotaPermit {
                    core: Arc::clone(&self.core),
                    bytes: cost,
                    small_bytes: cost,
                    holds_large_slot: false,
                },
                false,
            ))
        } else {
            if inner.large_holder {
                return None;
            }
            inner.available -= cost;
            inner.small_used = inner.small_used.saturating_sub(prev_small_bytes);
            inner.large_holder = true;
            Some((
                QuotaPermit {
                    core: Arc::clone(&self.core),
                    bytes: cost,
                    small_bytes: 0,
                    holds_large_slot: true,
                },
                true,
            ))
        }
    }

    fn try_acquire_cost(&self, cost: usize) -> Option<QuotaPermit> {
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.available >= cost {
            inner.available -= cost;
            Some(QuotaPermit {
                core: Arc::clone(&self.core),
                bytes: cost,
                small_bytes: 0,
                holds_large_slot: false,
            })
        } else {
            None
        }
    }

    /// 无囤积异步获取配额：先注册并激活 `Notified` 再查锁杜绝丢唤醒；不满足时绝不扣减剩余字节。
    pub(crate) async fn acquire_cost(&self, cost: usize) -> QuotaPermit {
        loop {
            let notified = self.core.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(permit) = self.try_acquire_cost(cost) {
                return permit;
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn available_global(&self) -> usize {
        self.available()
    }
}

#[cfg(test)]
#[path = "quota_tests.rs"]
mod tests;
