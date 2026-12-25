//! 中继桥接无囤积在途字节配额池。
//!
//! - 全局共享 `available` 字节池与 `Notify`：等待大帧配额时绝不预扣或锁定剩余字节，
//!   彻底消除 `Semaphore` 严格 FIFO 引发的全中继小帧 HoL 队头阻塞。
//! - RAII `QuotaPermit` 在正常完成、对端断开或任务取消释放时自动归还字节并唤醒所有等待者，确保零泄漏。

use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Notify;

/// 全进程默认在途字节上限（64 MiB）与单桥单方向预读反压上限（1 MiB）。
pub(crate) const DEFAULT_GLOBAL_INFLIGHT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_DIR_INFLIGHT_BYTES: usize = 1024 * 1024;

struct QuotaCore {
    available: StdMutex<usize>,
    notify: Notify,
}

/// 全局在途字节配额持有令牌：释放时归还字节并通知全部等待者，保证取消或断开零泄漏。
pub(crate) struct QuotaPermit {
    core: Arc<QuotaCore>,
    bytes: usize,
}

impl Drop for QuotaPermit {
    fn drop(&mut self) {
        let mut avail = self
            .core
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *avail = avail.saturating_add(self.bytes);
        drop(avail);
        self.core.notify.notify_waiters();
    }
}

/// 中继桥接在途字节配额：无囤积全局配额池配合单方向反压阈值，兼顾内存封顶与小帧低延迟直通。
#[derive(Clone)]
pub(crate) struct InflightQuota {
    core: Arc<QuotaCore>,
    global_limit: usize,
    dir_limit: usize,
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
        Self {
            core: Arc::new(QuotaCore {
                available: StdMutex::new(global_limit),
                notify: Notify::new(),
            }),
            global_limit,
            dir_limit,
        }
    }

    pub(crate) fn dir_limit(&self) -> usize {
        self.dir_limit
    }

    /// 单条合法大消息按 `min(len, global_limit)` 计费，既阻止超额并发又不因单帧超限死锁。
    pub(crate) fn permit_cost(&self, bytes: usize) -> usize {
        bytes.clamp(1, self.global_limit)
    }

    pub(crate) fn available(&self) -> usize {
        *self
            .core
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn try_acquire(&self, bytes: usize) -> Option<QuotaPermit> {
        self.try_acquire_cost(self.permit_cost(bytes))
    }

    fn try_acquire_cost(&self, cost: usize) -> Option<QuotaPermit> {
        let mut avail = self
            .core
            .available
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *avail >= cost {
            *avail -= cost;
            Some(QuotaPermit {
                core: Arc::clone(&self.core),
                bytes: cost,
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
