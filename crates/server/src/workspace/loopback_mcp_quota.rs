//! 环回 MCP 分层并发配额控制器：全局连接上限、未鉴权连接独立配额与按令牌摘要隔离的单会话执行配额。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::util::lock_unpoisoned;

pub(super) const MAX_CONCURRENT_CONNS: usize = 128;
pub(super) const MAX_UNAUTH_CONNS: usize = 16;
pub(super) const MAX_EXEC_PER_SESSION: usize = 64;

/// 按会话（令牌 SHA-256 摘要）跟踪并发工具执行数的 RAII 守卫。
pub(super) struct SessionExecPermit {
    limiter: Arc<StdMutex<HashMap<String, usize>>>,
    key: String,
}

impl Drop for SessionExecPermit {
    fn drop(&mut self) {
        let mut counts = lock_unpoisoned(&self.limiter);
        if let Some(count) = counts.get_mut(&self.key) {
            if *count <= 1 {
                counts.remove(&self.key);
            } else {
                *count -= 1;
            }
        }
    }
}

/// 环回 RPC 共享并发配额账本（杜绝未鉴权连接占满全部许可及单会话打满饿死其他会话）。
pub(super) struct LoopbackQuota {
    global: Arc<Semaphore>,
    unauth: Arc<Semaphore>,
    per_session: Arc<StdMutex<HashMap<String, usize>>>,
    max_per_session: usize,
}

impl LoopbackQuota {
    pub(super) fn new(max_global: usize, max_unauth: usize, max_per_session: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(max_global)),
            unauth: Arc::new(Semaphore::new(max_unauth)),
            per_session: Arc::new(StdMutex::new(HashMap::new())),
            max_per_session,
        }
    }

    pub(super) fn default_limits() -> Self {
        Self::new(MAX_CONCURRENT_CONNS, MAX_UNAUTH_CONNS, MAX_EXEC_PER_SESSION)
    }

    pub(super) fn try_acquire_global(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.global).try_acquire_owned().ok()
    }

    pub(super) fn try_acquire_unauth(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.unauth).try_acquire_owned().ok()
    }

    pub(super) fn try_acquire_session(&self, token: &str) -> Option<SessionExecPermit> {
        let key = crate::util::sha256_hex(token.as_bytes());
        let mut counts = lock_unpoisoned(&self.per_session);
        let cur = counts.get(&key).copied().unwrap_or(0);
        if cur >= self.max_per_session {
            return None;
        }
        counts.insert(key.clone(), cur + 1);
        Some(SessionExecPermit {
            limiter: Arc::clone(&self.per_session),
            key,
        })
    }
}
