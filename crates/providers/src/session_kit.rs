//! 常驻 CLI 会话的公共生命周期原语与纯映射工具（供 ACP / Codex / Claude 复用）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::{Mutex as StateLock, MutexGuard};
use std::time::Duration;

use mesh_protocol::{
    ErrorCode, ErrorPayload, ExternalMcpServer, ProviderInfo, ProviderKind, TurnUsage,
};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, mpsc};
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

/// 构造经 MCP 密钥脱敏的协议错误载荷（供各 CLI 驱动统一收口，防止漏脱敏）。
pub(crate) fn redacted_error(
    code: ErrorCode,
    detail: &str,
    mcp_servers: &[ExternalMcpServer],
) -> ErrorPayload {
    ErrorPayload::new(code, redact_mcp_secrets(detail, mcp_servers))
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
        stale: None,
        checked_at: None,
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

/// 回合终态归一化并推送 `TurnFinished`：已取消的轮次一律按打断收尾，且不携带成功标记与错误。
///
/// 调用方须先经 `TurnFlags::finish_turn` 认领收尾权并传入其返回的 `cancelled`。
pub(crate) fn emit_turn_finished(
    events: &mpsc::UnboundedSender<DriverEvent>,
    cancelled: bool,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) {
    let _ = events.send(DriverEvent::TurnFinished {
        ok: ok && !cancelled,
        interrupted: interrupted || cancelled,
        error: error.filter(|_| !cancelled),
        usage,
    });
}

/// 轮号和状态在同一短临界区内变更，过期任务不能用上一轮的检查结果结束新轮。
#[derive(Default)]
struct TurnState {
    generation: u64,
    active: bool,
    cancelled: bool,
    stopped: bool,
}

#[derive(Default)]
pub(crate) struct TurnFlags {
    state: StateLock<TurnState>,
    cancel_signal: Notify,
}

impl TurnFlags {
    fn snapshot(&self) -> MutexGuard<'_, TurnState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn ensure_running(&self) -> Result<(), ProviderError> {
        if self.is_stopped() {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        Ok(())
    }

    pub(crate) fn try_begin_turn(&self) -> Result<u64, ProviderError> {
        let mut state = self.snapshot();
        if state.stopped {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if state.active {
            return Err(ProviderError::Process("当前已有轮次在执行".into()));
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| ProviderError::Process("会话轮次已耗尽".into()))?;
        state.active = true;
        state.cancelled = false;
        Ok(state.generation)
    }

    pub(crate) fn current(&self) -> Option<u64> {
        let state = self.snapshot();
        state.active.then_some(state.generation)
    }

    pub(crate) fn running(&self, turn_gen: u64) -> bool {
        let state = self.snapshot();
        state.active && state.generation == turn_gen && !state.cancelled && !state.stopped
    }

    /// 原子认领本轮收尾权并返回最终取消状态；旧轮和重复收尾都没有认领权。
    pub(crate) fn finish_turn(&self, turn_gen: u64) -> Option<bool> {
        let mut state = self.snapshot();
        if !state.active || state.generation != turn_gen {
            return None;
        }
        state.active = false;
        Some(state.cancelled)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.snapshot().active
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.snapshot().cancelled
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.snapshot().stopped
    }

    pub(crate) fn is_active_uncancelled(&self) -> bool {
        let state = self.snapshot();
        state.active && !state.cancelled && !state.stopped
    }

    pub(crate) fn mark_cancelled(&self) -> Option<u64> {
        let mut state = self.snapshot();
        if !state.active || state.cancelled {
            return None;
        }
        state.cancelled = true;
        self.cancel_signal.notify_waiters();
        Some(state.generation)
    }

    pub(crate) async fn wait_cancelled(&self, turn_gen: u64) {
        // 先注册再核对状态，打断发生在注册前也不会丢失唤醒。
        let notified = self.cancel_signal.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.running(turn_gen) {
            notified.await;
        }
    }

    pub(crate) fn mark_stopped(&self) {
        let mut state = self.snapshot();
        state.stopped = true;
        state.cancelled = true;
        self.cancel_signal.notify_waiters();
    }

    pub(crate) fn current_and_cancelled(&self) -> (Option<u64>, bool) {
        let state = self.snapshot();
        (state.active.then_some(state.generation), state.cancelled)
    }

    #[cfg(test)]
    pub(crate) fn set_active_for_test(&self, active: bool) {
        self.snapshot().active = active;
    }

    #[cfg(test)]
    pub(crate) fn set_cancelled_for_test(&self, cancelled: bool) {
        self.snapshot().cancelled = cancelled;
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

    /// 先摘槽并释放槽锁，再等待进程回收，期间 `get_alive` / `is_current` 不被阻塞。
    pub(crate) async fn shutdown(&self) {
        let conn = self.inner.lock().await.take();
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }

    /// 命中谓词时摘除并返回连接句柄（锁外由调用方回收），未命中返回 `None`。
    pub(crate) async fn take_if(&self, pred: impl FnOnce(&Arc<T>) -> bool) -> Option<Arc<T>> {
        let mut guard = self.inner.lock().await;
        if guard.as_ref().is_some_and(pred) {
            guard.take()
        } else {
            None
        }
    }

    /// 主动摘槽并关停常驻进程；若确有连接被摘除且会话未停止，统一广播 `ProcessStateChanged { alive: false }`。
    pub(crate) async fn detach_if_and_shutdown(
        &self,
        pred: impl FnOnce(&Arc<T>) -> bool,
        events: &mpsc::UnboundedSender<DriverEvent>,
        flags: &TurnFlags,
    ) -> bool {
        let Some(conn) = self.take_if(pred).await else {
            return false;
        };
        Self::shutdown_detached(conn, events, flags).await;
        true
    }

    /// 回收已摘除的常驻连接，并在会话未停止时统一广播进程离线，杜绝主动摘槽漏发 `alive: false`。
    pub(crate) async fn shutdown_detached(
        conn: Arc<T>,
        events: &mpsc::UnboundedSender<DriverEvent>,
        flags: &TurnFlags,
    ) {
        conn.shutdown().await;
        if !flags.is_stopped() {
            let _ = events.send(DriverEvent::ProcessStateChanged { alive: false });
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

    /// 在未停机前提下安装新连接（若覆盖旧连接则在释放锁后关停旧连接）；若并发收到 `stop()` 则立即关闭新连接并返回错误。
    pub(crate) async fn install(
        &self,
        conn: Arc<T>,
        flags: &TurnFlags,
    ) -> Result<(), ProviderError> {
        let replaced = {
            let mut guard = self.inner.lock().await;
            if flags.is_stopped() {
                drop(guard);
                conn.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            guard.replace(conn)
        };
        if let Some(old) = replaced {
            old.shutdown().await;
        }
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

/// 连接关闭收尾所需的上下文（驱动名、原始 stderr 与回合/事件通道）。
pub(crate) struct ConnClosed<'a> {
    pub driver: &'a str,
    pub stderr: &'a str,
    pub mcp_servers: &'a [ExternalMcpServer],
    pub flags: &'a TurnFlags,
    pub events: &'a mpsc::UnboundedSender<DriverEvent>,
}

/// 连接关闭统一收尾：清槽 -> 记录退出日志 -> 以 `AgentExited` 结束在途回合 -> 广播进程离线。
///
/// `is_owner` 判定退出的连接是否仍占据槽位；旧连接退出返回 `false` 且不做任何收尾。
/// `finish_turn(轮号, 是否被取消, 错误)` 由驱动实现各自的回合收尾（含私有状态清理）。
pub(crate) async fn on_conn_closed<T, Fut>(
    slot: &ConnSlot<T>,
    is_owner: impl FnOnce(&Arc<T>) -> bool,
    closed: ConnClosed<'_>,
    finish_turn: impl FnOnce(u64, bool, Option<ErrorPayload>) -> Fut,
) -> bool
where
    T: LiveProcess,
    Fut: Future<Output = ()>,
{
    if !slot.clear_if(is_owner).await {
        return false;
    }
    let (turn_gen, cancelled) = closed.flags.current_and_cancelled();
    let stderr = log_process_exit(
        closed.driver,
        closed.stderr,
        closed.mcp_servers,
        closed.flags.is_stopped(),
    );
    if let Some(turn_gen) = turn_gen {
        let error = (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, stderr));
        finish_turn(turn_gen, cancelled, error).await;
    }
    let _ = closed
        .events
        .send(DriverEvent::ProcessStateChanged { alive: false });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_wakes_existing_and_late_waiters() {
        let flags = TurnFlags::default();
        let generation = flags.try_begin_turn().unwrap();
        let waiting = flags.wait_cancelled(generation);
        tokio::pin!(waiting);
        tokio::select! { biased;
            _ = &mut waiting => panic!("轮次仍在运行"),
            _ = std::future::ready(()) => {}
        }
        flags.mark_cancelled();
        tokio::time::timeout(Duration::from_secs(1), async {
            waiting.await;
            flags.wait_cancelled(generation).await;
        })
        .await
        .unwrap();
    }

    struct SlowConn {
        started: Notify,
        release: Notify,
    }

    impl LiveProcess for SlowConn {
        fn is_closed(&self) -> bool {
            false
        }

        fn pid(&self) -> Option<u32> {
            None
        }

        async fn shutdown(&self) {
            self.started.notify_one();
            self.release.notified().await;
        }
    }

    #[tokio::test]
    async fn shutdown_does_not_hold_slot_lock_while_reaping() {
        let slot = Arc::new(ConnSlot::default());
        let conn = Arc::new(SlowConn {
            started: Notify::new(),
            release: Notify::new(),
        });
        slot.set(Arc::clone(&conn)).await;
        let task = tokio::spawn({
            let slot = Arc::clone(&slot);
            async move { slot.shutdown().await }
        });
        conn.started.notified().await;

        let probe = async {
            assert!(slot.get_alive().await.is_none());
            assert!(!slot.is_current(&conn).await);
        };
        tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .expect("shutdown 期间槽位查询不应被阻塞");

        conn.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("shutdown 应在连接释放后返回")
            .expect("shutdown 任务异常");
    }
}
