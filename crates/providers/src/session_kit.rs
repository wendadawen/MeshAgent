//! 常驻 CLI 会话的公共生命周期原语与纯映射工具（供 ACP / Codex / Claude 复用）。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::{Mutex as StateLock, MutexGuard};
use std::time::Duration;

use mesh_protocol::{
    ErrorCode, ErrorPayload, ExternalMcpServer, ModelInfo, ProviderInfo, ProviderKind, TurnUsage,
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

/// 构造已就绪 CLI 的标准 `ProviderInfo`。
pub(crate) fn available_provider_info(
    kind: ProviderKind,
    meta: (&str, &str),
    version: Option<String>,
    default_model: Option<String>,
    models: Vec<ModelInfo>,
    native_steer: bool,
    native_compact: bool,
) -> ProviderInfo {
    ProviderInfo {
        available: true,
        version,
        default_model,
        models,
        native_steer,
        native_compact,
        ..unavailable_provider_info(kind, meta.0, meta.1)
    }
}

/// 按首选键顺序提取 JSON 字符串或具名文本字段，未命中时不序列化原始 JSON。
pub(crate) fn brief_json_text(value: &Value, keys: &[&str]) -> Option<String> {
    if let Some(text) = value.as_str() {
        return trim_non_empty(Some(text));
    }
    keys.iter()
        .find_map(|key| trim_non_empty(value.get(*key).and_then(Value::as_str)))
}

/// 按首选键顺序提取工具输入/输出 JSON 的可读摘要，空字符串与空容器返回空串。
pub(crate) fn brief_json_value(value: &Value, keys: &[&str]) -> String {
    if let Some(text) = brief_json_text(value, keys) {
        return text;
    }
    match value {
        Value::String(_) | Value::Null => String::new(),
        _ => match value.to_string() {
            raw if matches!(raw.as_str(), "{}" | "[]") => String::new(),
            raw => raw,
        },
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
    /// 当前活跃轮次绑定的连接安装代号（`ConnSlot::generation`），防止旧连接延迟收尾误杀新轮。
    owner_conn_gen: Option<u64>,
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
        (!self.is_stopped())
            .then_some(())
            .ok_or_else(|| ProviderError::Process("会话已停止".into()))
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
        state.owner_conn_gen = None;
        Ok(state.generation)
    }
    /// 将当前活跃轮次绑定到指定连接安装代号；轮号变化、已取消或已停机时返回 `false`。
    pub(crate) fn bind_conn(&self, turn_gen: u64, conn_gen: u64) -> bool {
        let mut state = self.snapshot();
        if !state.active || state.generation != turn_gen || state.cancelled || state.stopped {
            return false;
        }
        state.owner_conn_gen = Some(conn_gen);
        true
    }
    /// 仅当活跃轮次确实绑定到指定连接代号时返回轮号。
    pub(crate) fn current_for_conn(&self, conn_gen: u64) -> Option<u64> {
        self.current_and_cancelled_for_conn(conn_gen)
            .map(|(g, _)| g)
    }
    /// 仅当活跃轮次确实绑定到指定连接代号时返回 `(轮号, 是否已取消)`。
    pub(crate) fn current_and_cancelled_for_conn(&self, conn_gen: u64) -> Option<(u64, bool)> {
        let state = self.snapshot();
        (state.active && state.owner_conn_gen == Some(conn_gen))
            .then_some((state.generation, state.cancelled))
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
        state.owner_conn_gen = None;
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
    #[cfg(test)]
    pub(crate) fn set_active_for_test(&self, active: bool) {
        self.snapshot().active = active;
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
        self.items
            .lock()
            .await
            .drain()
            .map(|(_, item)| item)
            .collect()
    }

    /// 仅排空满足谓词的条目（如按连接指针隔离取消，避免误撤新连接上的待决审批与提问）。
    pub(crate) async fn drain_if(&self, mut pred: impl FnMut(&T) -> bool) -> Vec<T> {
        let mut map = self.items.lock().await;
        let keys: Vec<String> = map
            .iter()
            .filter(|&(_, item)| pred(item))
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| map.remove(&k)).collect()
    }
    /// `target` 为 `Some` 时仅排空匹配条目，为 `None` 时全量排空。
    pub(crate) async fn drain_matching<K>(
        &self,
        target: Option<&K>,
        mut matches: impl FnMut(&T, &K) -> bool,
    ) -> Vec<T> {
        match target {
            Some(key) => self.drain_if(|item| matches(item, key)).await,
            None => self.drain().await,
        }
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
struct SlotInner<T> {
    conn: Option<Arc<T>>,
    /// 单调递增的连接安装代号，用于判定延迟收尾是否已被更新连接取代。
    generation: u64,
}
/// 从 `ConnSlot` 摘出的连接及其安装代号，交由 `shutdown_detached` 在锁外停机并按代号广播离线。
pub(crate) struct DetachedConn<T> {
    conn: Arc<T>,
    generation: u64,
}
impl<T> DetachedConn<T> {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}
/// 常驻连接槽位：封装判活、PID 查询、旧连接归属比对与代号隔离的安全停机。
pub(crate) struct ConnSlot<T> {
    inner: Mutex<SlotInner<T>>,
}
impl<T> Default for ConnSlot<T> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                conn: None,
                generation: 0,
            }),
        }
    }
}

impl<T: LiveProcess> ConnSlot<T> {
    pub(crate) async fn get(&self) -> Option<Arc<T>> {
        self.inner.lock().await.conn.clone()
    }
    pub(crate) async fn get_alive(&self) -> Option<Arc<T>> {
        self.inner
            .lock()
            .await
            .conn
            .as_ref()
            .filter(|c| !c.is_closed())
            .cloned()
    }
    /// 持槽锁原子核对连接存活且绑定指定活跃轮次 `turn_gen`，防 `warm_up()` 替换连接后把打断发错目标。
    pub(crate) async fn get_alive_for_turn(
        &self,
        flags: &TurnFlags,
        turn_gen: u64,
    ) -> Option<Arc<T>> {
        let guard = self.inner.lock().await;
        let conn = guard.conn.as_ref().filter(|conn| !conn.is_closed())?;
        (flags.current_for_conn(guard.generation) == Some(turn_gen)).then(|| Arc::clone(conn))
    }
    /// 先摘槽并释放槽锁，再等待进程回收，期间 `get_alive` / `is_current` 不被阻塞。
    pub(crate) async fn shutdown(&self) {
        let conn = self.inner.lock().await.conn.take();
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }
    /// 命中谓词时摘除并返回带代号的连接句柄（锁外由调用方回收），未命中返回 `None`。
    pub(crate) async fn take_if(
        &self,
        pred: impl FnOnce(&Arc<T>) -> bool,
    ) -> Option<DetachedConn<T>> {
        let mut guard = self.inner.lock().await;
        let generation = guard.generation;
        guard
            .conn
            .take_if(|conn| pred(conn))
            .map(|conn| DetachedConn { conn, generation })
    }

    /// 主动摘槽并关停常驻进程；仅当停机完毕后槽位仍为空且无更新连接装入时，广播 `ProcessStateChanged { alive: false }`。
    pub(crate) async fn detach_if_and_shutdown(
        &self,
        pred: impl FnOnce(&Arc<T>) -> bool,
        events: &mpsc::UnboundedSender<DriverEvent>,
        flags: &TurnFlags,
    ) -> bool {
        let Some(detached) = self.take_if(pred).await else {
            return false;
        };
        self.shutdown_detached(detached, events, flags).await;
        true
    }

    /// 回收已摘除的常驻连接；仅在无新连接取代该代号且会话未停止时广播进程离线，杜绝旧连接覆盖新连接 `alive: true`。
    pub(crate) async fn shutdown_detached(
        &self,
        detached: DetachedConn<T>,
        events: &mpsc::UnboundedSender<DriverEvent>,
        flags: &TurnFlags,
    ) {
        detached.conn.shutdown().await;
        let still_empty = {
            let guard = self.inner.lock().await;
            guard.conn.is_none() && guard.generation == detached.generation
        };
        if still_empty && !flags.is_stopped() {
            let _ = events.send(DriverEvent::ProcessStateChanged { alive: false });
        }
    }

    #[cfg(test)]
    pub(crate) async fn is_current(&self, target: &Arc<T>) -> bool {
        self.generation_of(target).await.is_some()
    }

    /// 若 `target` 仍为当前槽位连接，返回其安装代号。
    pub(crate) async fn generation_of(&self, target: &Arc<T>) -> Option<u64> {
        let guard = self.inner.lock().await;
        guard
            .conn
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, target))
            .then_some(guard.generation)
    }

    /// 持槽锁原子核对 `target` 仍为当前连接并绑定 `turn_gen`，与 `take_if` 严格互斥（锁序 `inner -> TurnFlags::state`）。
    pub async fn bind_turn(
        &self,
        target: &Arc<T>,
        flags: &TurnFlags,
        turn_gen: u64,
    ) -> Option<u64> {
        let guard = self.inner.lock().await;
        if !guard
            .conn
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, target))
        {
            return None;
        }
        flags
            .bind_conn(turn_gen, guard.generation)
            .then_some(guard.generation)
    }

    #[cfg(test)]
    pub(crate) async fn set(&self, conn: Arc<T>) {
        let mut guard = self.inner.lock().await;
        guard.generation = guard.generation.wrapping_add(1);
        guard.conn = Some(conn);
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
            guard.generation = guard.generation.wrapping_add(1);
            guard.conn.replace(conn)
        };
        if let Some(old) = replaced {
            old.shutdown().await;
        }
        Ok(())
    }

    pub(crate) async fn process_status(&self) -> DriverProcessStatus {
        let guard = self.inner.lock().await;
        match guard.conn.as_ref() {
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

/// 连接关闭统一收尾：摘槽 -> 记录退出日志 -> 以 `AgentExited` 结束在途回合 -> 关停回收子进程 -> 无更新连接时广播进程离线。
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
    let Some(detached) = slot.take_if(is_owner).await else {
        return false;
    };
    let turn_state = closed
        .flags
        .current_and_cancelled_for_conn(detached.generation);
    let stderr = log_process_exit(
        closed.driver,
        closed.stderr,
        closed.mcp_servers,
        closed.flags.is_stopped(),
    );
    if let Some((turn_gen, cancelled)) = turn_state {
        let error = (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, stderr));
        finish_turn(turn_gen, cancelled, error).await;
    }
    slot.shutdown_detached(detached, closed.events, closed.flags)
        .await;
    true
}

#[cfg(test)]
#[path = "session_kit_tests.rs"]
mod tests;
