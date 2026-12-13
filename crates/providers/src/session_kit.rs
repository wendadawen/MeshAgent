//! 常驻 CLI 会话的公共生命周期原语与纯映射工具（供 ACP / Codex / Claude 复用）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ExternalMcpServer, ProviderInfo, ProviderKind};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::auto_compact::auto_compact_spec;
use crate::process::redact_mcp_secrets;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverProcessStatus, ProviderError};

/// `stop()` 排空待决审批/提问回调的有界超时。
pub(crate) const STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);

/// 裁剪可选字符串，空白视为空。
pub(crate) fn trim_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 构造未安装或不可用 CLI 的标准 `ProviderInfo`。
pub(crate) fn unavailable_provider_info(
    kind: ProviderKind,
    label: &str,
    protocol: &str,
) -> ProviderInfo {
    ProviderInfo {
        kind,
        label: label.into(),
        protocol: protocol.into(),
        available: false,
        version: None,
        default_model: None,
        models: Vec::new(),
        native_steer: false,
        native_compact: false,
        auto_compact: auto_compact_spec(kind),
    }
}

/// 按首选键顺序提取工具输入/输出 JSON 的可读摘要，空容器返回空串。
pub(crate) fn brief_json_value(value: &Value, keys: &[&str]) -> String {
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    for key in keys {
        if let Some(text) = value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return text.to_string();
        }
    }
    let raw = value.to_string();
    if matches!(raw.as_str(), "null" | "{}" | "[]") {
        String::new()
    } else {
        raw
    }
}

/// 去重更新并推送 `DriverEvent::ExternalId`（仅在 ID 变化时发事件）。
pub(crate) async fn publish_external_id(
    slot: &Mutex<Option<String>>,
    events: &mpsc::UnboundedSender<DriverEvent>,
    next: String,
) {
    let changed = {
        let mut guard = slot.lock().await;
        let diff = guard.as_deref() != Some(next.as_str());
        *guard = Some(next.clone());
        diff
    };
    if changed {
        let _ = events.send(DriverEvent::ExternalId { external_id: next });
    }
}

/// 脱敏异常退出 stderr 并按非主动停止状态记录警告日志，返回脱敏后的 stderr。
pub(crate) fn log_process_exit(
    driver_name: &str,
    raw_stderr: &str,
    mcp_servers: &[ExternalMcpServer],
    stopped: bool,
) -> String {
    let stderr = redact_mcp_secrets(raw_stderr, mcp_servers);
    if !stderr.is_empty() && !stopped {
        warn!("{driver_name} 常驻进程退出，stderr: {stderr}");
    }
    stderr
}

/// 常驻会话的轮次活跃、打断与停机原子状态机。
#[derive(Default)]
pub(crate) struct TurnFlags {
    turn_active: AtomicBool,
    cancelled: AtomicBool,
    stopped: AtomicBool,
}

impl TurnFlags {
    pub(crate) fn ensure_running(&self) -> Result<(), ProviderError> {
        if self.is_stopped() {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        Ok(())
    }

    /// 原子抢占新一轮执行权并清零取消标记。
    pub(crate) fn try_begin_turn(&self) -> Result<(), ProviderError> {
        self.ensure_running()?;
        if self
            .turn_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ProviderError::Process("当前已有轮次在执行".into()));
        }
        self.cancelled.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// 结束当前轮次，返回此前是否处于活跃态（用于保证 `TurnFinished` 仅发一次）。
    pub(crate) fn finish_turn(&self) -> bool {
        self.turn_active.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.turn_active.load(Ordering::SeqCst)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn is_active_uncancelled(&self) -> bool {
        self.is_active() && !self.is_cancelled() && !self.is_stopped()
    }

    /// 标记当前活跃轮次已打断；若当前空闲则返回 `false`。
    pub(crate) fn mark_cancelled(&self) -> bool {
        if !self.is_active() {
            return false;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        true
    }

    pub(crate) fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_active_for_test(&self, active: bool) {
        self.turn_active.store(active, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn set_cancelled_for_test(&self, cancelled: bool) {
        self.cancelled.store(cancelled, Ordering::SeqCst);
    }
}

/// 待决审批或提问请求表（统一生成 UUID、按 ID 取出校验与全量排空）。
pub(crate) struct PendingMap<T> {
    items: Mutex<HashMap<String, T>>,
}

impl<T> Default for PendingMap<T> {
    fn default() -> Self {
        Self {
            items: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> PendingMap<T> {
    pub(crate) async fn insert_new(&self, item: T) -> String {
        let id = Uuid::new_v4().to_string();
        self.items.lock().await.insert(id.clone(), item);
        id
    }

    /// 持锁二次校验状态后插入，杜绝打断竞态下残留孤儿请求。
    pub(crate) async fn insert_if(&self, allow: impl FnOnce() -> bool, item: T) -> Option<String> {
        let mut map = self.items.lock().await;
        if !allow() {
            return None;
        }
        let id = Uuid::new_v4().to_string();
        map.insert(id.clone(), item);
        Some(id)
    }

    pub(crate) async fn take(&self, id: &str, missing_prefix: &str) -> Result<T, ProviderError> {
        self.items
            .lock()
            .await
            .remove(id)
            .ok_or_else(|| ProviderError::InvalidInput(format!("{missing_prefix}: {id}")))
    }

    pub(crate) async fn drain(&self) -> Vec<T> {
        let mut map = self.items.lock().await;
        map.drain().map(|(_, item)| item).collect()
    }

    #[cfg(test)]
    pub(crate) async fn is_empty(&self) -> bool {
        self.items.lock().await.is_empty()
    }
}

/// 具备存活探测、PID 查询与幂等关闭能力的底层常驻连接抽象。
pub(crate) trait LiveProcess: Send + Sync {
    fn is_closed(&self) -> bool;
    fn pid(&self) -> Option<u32>;
    fn shutdown(&self) -> impl Future<Output = ()> + Send;
}

impl LiveProcess for NdjsonChannel {
    fn is_closed(&self) -> bool {
        NdjsonChannel::is_closed(self)
    }

    fn pid(&self) -> Option<u32> {
        NdjsonChannel::pid(self)
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        NdjsonChannel::shutdown(self)
    }
}

/// 常驻连接槽位：封装判活、PID 查询、旧连接归属比对与安全停机。
pub(crate) struct ConnSlot<T> {
    inner: Mutex<Option<Arc<T>>>,
}

impl<T> Default for ConnSlot<T> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl<T: LiveProcess> ConnSlot<T> {
    pub(crate) async fn get(&self) -> Option<Arc<T>> {
        self.inner.lock().await.clone()
    }

    pub(crate) async fn get_alive(&self) -> Option<Arc<T>> {
        self.inner
            .lock()
            .await
            .as_ref()
            .filter(|conn| !conn.is_closed())
            .cloned()
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(conn) = self.inner.lock().await.take() {
            conn.shutdown().await;
        }
    }

    pub(crate) async fn is_current(&self, target: &Arc<T>) -> bool {
        self.inner
            .lock()
            .await
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, target))
    }

    /// 命中给定条件（如按 `Arc::ptr_eq` 比对连接归属）时清槽并返回 `true`。
    pub(crate) async fn clear_if(&self, pred: impl FnOnce(&Arc<T>) -> bool) -> bool {
        let mut guard = self.inner.lock().await;
        if guard.as_ref().is_some_and(pred) {
            *guard = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) async fn set(&self, conn: Arc<T>) {
        *self.inner.lock().await = Some(conn);
    }

    /// 在未停机前提下安装新连接；若并发收到 `stop()` 则立即关闭新连接并返回错误。
    pub(crate) async fn install(
        &self,
        conn: Arc<T>,
        flags: &TurnFlags,
    ) -> Result<(), ProviderError> {
        let mut guard = self.inner.lock().await;
        if flags.is_stopped() {
            drop(guard);
            conn.shutdown().await;
            return Err(ProviderError::Process("会话已停止".into()));
        }
        *guard = Some(conn);
        Ok(())
    }

    pub(crate) async fn process_status(&self) -> DriverProcessStatus {
        let guard = self.inner.lock().await;
        match guard.as_ref() {
            Some(live) if !live.is_closed() => DriverProcessStatus {
                alive: true,
                pid: live.pid(),
            },
            _ => DriverProcessStatus {
                alive: false,
                pid: None,
            },
        }
    }
}
