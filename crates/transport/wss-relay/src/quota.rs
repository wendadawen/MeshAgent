//! 中继桥接无囤积在途字节配额池。
//!
//! - 全局共享 `available` 字节池与 `Notify`：等待大帧配额时绝不预扣或锁定剩余字节，
//!   彻底消除 `Semaphore` 严格 FIFO 引发的全中继小帧 HoL 队头阻塞。
//! - 三层无死锁配额划分（默认 64 MiB 全局）：
//!   - 小消息池（`≤ dir_limit` 即 1 MiB）与中大消息池（`1 MiB < msg ≤ 8 MiB`，默认上限 24 MiB）共享 `shared_limit`（28 MiB），
//!     预留 4 MiB `small_headroom` 保证小帧与控制通信永远不被中大帧饿死，同时允许多路 4 MiB 大帧并发推进；
//!   - 独占巨型预留区（`jumbo_reserve` = 36 MiB）：仅当消息超过 8 MiB 或中大池已满时才原子晋升独占巨型槽，
//!     杜绝多条 36 MiB 消息互相等待死锁。
//! - RAII `QuotaPermit` 在正常完成、对端断开或任务取消释放时自动归还字节与槽位，确保零泄漏。

use std::sync::{Arc, Mutex as StdMutex};

use mesh_transport::shared::MAX_WS_MESSAGE_BYTES;
use tokio::sync::Notify;
use tokio::sync::futures::OwnedNotified;

/// 全进程默认在途字节上限（64 MiB）与单桥单方向预读反压上限（1 MiB）。
pub(crate) const DEFAULT_GLOBAL_INFLIGHT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_DIR_INFLIGHT_BYTES: usize = 1024 * 1024;
const SMALL_HEADROOM_CAP_BYTES: usize = 4 * 1024 * 1024;
const MEDIUM_MSG_CAP_BYTES: usize = 8 * 1024 * 1024;

/// 帧级配额申请触发的层级晋升。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Promotion {
    None,
    ToMedium,
    ToJumbo,
}

struct QuotaInner {
    available: usize,
    /// 小消息池（`≤ dir_limit`）已占用字节。
    small_used: usize,
    /// 中大消息池（`dir_limit < msg ≤ medium_msg_cap`）已占用字节（允许多路并发）。
    medium_used: usize,
    /// 是否已有 1 条巨型消息正在占用 `jumbo_reserve`（最多 1 条，杜绝多条 36 MiB 互相等待死锁）。
    jumbo_holder: bool,
}

struct QuotaCore {
    inner: StdMutex<QuotaInner>,
    notify: Arc<Notify>,
}

/// 全局在途字节配额持有令牌：释放时归还字节与层级占用并通知全部等待者，保证取消或断开零泄漏。
pub(crate) struct QuotaPermit {
    core: Arc<QuotaCore>,
    bytes: usize,
    small_bytes: usize,
    medium_bytes: usize,
    holds_jumbo_slot: bool,
}

impl QuotaPermit {
    /// 将同条消息的后续分片令牌并入当前消息令牌，保持一次释放归还全部字节与巨型槽位。
    pub(crate) fn merge(&mut self, mut other: QuotaPermit) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.small_bytes = self.small_bytes.saturating_add(other.small_bytes);
        self.medium_bytes = self.medium_bytes.saturating_add(other.medium_bytes);
        self.holds_jumbo_slot |= other.holds_jumbo_slot;
        other.bytes = 0;
        other.small_bytes = 0;
        other.medium_bytes = 0;
        other.holds_jumbo_slot = false;
    }

    /// 晋升为中大消息池时将已计入小消息池的旧字节迁入 `medium_bytes`（调用方需已在锁内更新池计数）。
    pub(crate) fn mark_promoted_to_medium(&mut self) {
        self.medium_bytes = self.medium_bytes.saturating_add(self.small_bytes);
        self.small_bytes = 0;
    }

    /// 晋升为独占巨型槽位时将已计入小/中池的旧字节清零（调用方需已在锁内扣减池计数）。
    pub(crate) fn mark_promoted_to_jumbo(&mut self) {
        self.small_bytes = 0;
        self.medium_bytes = 0;
        self.holds_jumbo_slot = true;
    }

    pub(crate) fn bytes_len(&self) -> usize {
        self.bytes
    }

    pub(crate) fn small_len(&self) -> usize {
        self.small_bytes
    }

    pub(crate) fn medium_len(&self) -> usize {
        self.medium_bytes
    }

    pub(crate) fn holds_jumbo(&self) -> bool {
        self.holds_jumbo_slot
    }
}

impl Drop for QuotaPermit {
    fn drop(&mut self) {
        if self.bytes == 0
            && self.small_bytes == 0
            && self.medium_bytes == 0
            && !self.holds_jumbo_slot
        {
            return;
        }
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.available = inner.available.saturating_add(self.bytes);
        inner.small_used = inner.small_used.saturating_sub(self.small_bytes);
        inner.medium_used = inner.medium_used.saturating_sub(self.medium_bytes);
        if self.holds_jumbo_slot {
            inner.jumbo_holder = false;
        }
        drop(inner);
        self.core.notify.notify_waiters();
    }
}

/// 中继桥接在途字节配额：无囤积全局配额池配合多路中大池与巨型预留槽，兼顾内存封顶、并发吞吐与零死锁。
#[derive(Clone)]
pub(crate) struct InflightQuota {
    core: Arc<QuotaCore>,
    global_limit: usize,
    dir_limit: usize,
    /// 大于 0 时，保留该字节数专供单条超限巨型消息重组；小/中池共享 `shared_limit = global_limit - jumbo_reserve`。
    jumbo_reserve: usize,
    shared_limit: usize,
    medium_limit: usize,
    medium_msg_cap: usize,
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
        let jumbo_reserve = if global_limit > MAX_WS_MESSAGE_BYTES {
            MAX_WS_MESSAGE_BYTES
        } else {
            0
        };
        let shared_limit = global_limit.saturating_sub(jumbo_reserve);
        let small_headroom = (shared_limit / 4).min(SMALL_HEADROOM_CAP_BYTES);
        let medium_limit = shared_limit.saturating_sub(small_headroom);
        let medium_msg_cap = (medium_limit / 3).max(dir_limit).min(MEDIUM_MSG_CAP_BYTES);
        Self {
            core: Arc::new(QuotaCore {
                inner: StdMutex::new(QuotaInner {
                    available: global_limit,
                    small_used: 0,
                    medium_used: 0,
                    jumbo_holder: false,
                }),
                notify: Arc::new(Notify::new()),
            }),
            global_limit,
            dir_limit,
            jumbo_reserve,
            shared_limit,
            medium_limit,
            medium_msg_cap,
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
        if bytes == 0 {
            return Some(QuotaPermit {
                core: Arc::clone(&self.core),
                bytes: 0,
                small_bytes: 0,
                medium_bytes: 0,
                holds_jumbo_slot: false,
            });
        }
        self.try_acquire_cost(self.permit_cost(bytes))
    }

    /// 帧级配额申请：小帧走小池，跨 `dir_limit` 优先进入可多路并发的中大池，超 `medium_msg_cap` 或中大池满时原子晋升巨型槽。
    pub(crate) fn try_acquire_frame(
        &self,
        frame_bytes: usize,
        prev_msg_bytes: usize,
        prev_small_bytes: usize,
        prev_medium_bytes: usize,
        holds_jumbo_slot: bool,
    ) -> Option<(QuotaPermit, Promotion)> {
        let cost = self.permit_cost(frame_bytes);
        if self.jumbo_reserve == 0 {
            return self.try_acquire_cost(cost).map(|p| (p, Promotion::None));
        }
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.available < cost {
            return None;
        }
        if holds_jumbo_slot {
            inner.available -= cost;
            return Some((
                QuotaPermit {
                    core: Arc::clone(&self.core),
                    bytes: cost,
                    small_bytes: 0,
                    medium_bytes: 0,
                    holds_jumbo_slot: false,
                },
                Promotion::None,
            ));
        }
        let projected = prev_msg_bytes.saturating_add(cost);
        if projected <= self.dir_limit {
            if inner
                .small_used
                .saturating_add(inner.medium_used)
                .saturating_add(cost)
                > self.shared_limit
            {
                return None;
            }
            inner.available -= cost;
            inner.small_used = inner.small_used.saturating_add(cost);
            return Some((
                QuotaPermit {
                    core: Arc::clone(&self.core),
                    bytes: cost,
                    small_bytes: cost,
                    medium_bytes: 0,
                    holds_jumbo_slot: false,
                },
                Promotion::None,
            ));
        }
        if projected <= self.medium_msg_cap {
            let new_medium = inner
                .medium_used
                .saturating_add(prev_small_bytes)
                .saturating_add(cost);
            let new_shared = inner
                .small_used
                .saturating_sub(prev_small_bytes)
                .saturating_add(new_medium);
            if new_medium <= self.medium_limit && new_shared <= self.shared_limit {
                inner.available -= cost;
                inner.small_used = inner.small_used.saturating_sub(prev_small_bytes);
                inner.medium_used = new_medium;
                let promotion = if prev_medium_bytes == 0 {
                    Promotion::ToMedium
                } else {
                    Promotion::None
                };
                return Some((
                    QuotaPermit {
                        core: Arc::clone(&self.core),
                        bytes: cost,
                        small_bytes: 0,
                        medium_bytes: cost,
                        holds_jumbo_slot: false,
                    },
                    promotion,
                ));
            }
        }
        if inner.jumbo_holder {
            return None;
        }
        inner.available -= cost;
        inner.small_used = inner.small_used.saturating_sub(prev_small_bytes);
        inner.medium_used = inner.medium_used.saturating_sub(prev_medium_bytes);
        inner.jumbo_holder = true;
        let freed_shared = prev_small_bytes > 0 || prev_medium_bytes > 0;
        drop(inner);
        if freed_shared {
            self.core.notify.notify_waiters();
        }
        Some((
            QuotaPermit {
                core: Arc::clone(&self.core),
                bytes: cost,
                small_bytes: 0,
                medium_bytes: 0,
                holds_jumbo_slot: true,
            },
            Promotion::ToJumbo,
        ))
    }

    fn try_acquire_cost(&self, cost: usize) -> Option<QuotaPermit> {
        let mut inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.available >= cost {
            inner.available -= cost;
            Some(QuotaPermit {
                core: Arc::clone(&self.core),
                bytes: cost,
                small_bytes: 0,
                medium_bytes: 0,
                holds_jumbo_slot: false,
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

    #[cfg(test)]
    pub(crate) fn debug_state(&self) -> (usize, usize, usize, bool) {
        let inner = self.core.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.available,
            inner.small_used,
            inner.medium_used,
            inner.jumbo_holder,
        )
    }
}

#[cfg(test)]
#[path = "quota_tests.rs"]
mod tests;
