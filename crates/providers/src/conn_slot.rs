//! 常驻连接槽位（`ConnSlot`）：封装判活、PID 查询、轮次归属核对与代号隔离的安全停机。

use std::future::Future;
use std::sync::Arc;

use mesh_protocol::{ErrorCode, ErrorPayload, ExternalMcpServer};
use tokio::sync::{Mutex, mpsc};

use crate::session_kit::{TurnFlags, append_stderr_detail, log_process_exit};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverProcessStatus, ProviderError};

/// 具备存活探测、PID 查询与幂等关闭能力的底层常驻连接抽象。
pub(crate) trait LiveProcess: Send + Sync {
    fn is_closed(&self) -> bool;
    fn is_writable(&self) -> bool;
    fn pid(&self) -> Option<u32>;
    /// 同步标记关闭并强杀仍未回收的底层进程组（仅用于 `Drop` 无 Tokio runtime 兜底）。
    fn abort_and_kill_sync(&self) {}
    fn shutdown(&self) -> impl Future<Output = ()> + Send;
}

impl<T: AsRef<crate::stdio::jsonrpc::JsonRpcClient> + Send + Sync> LiveProcess for T {
    fn is_closed(&self) -> bool {
        self.as_ref().is_closed()
    }
    fn is_writable(&self) -> bool {
        self.as_ref().is_writable()
    }
    fn pid(&self) -> Option<u32> {
        self.as_ref().pid()
    }
    fn abort_and_kill_sync(&self) {
        self.as_ref().abort_and_kill_sync();
    }
    async fn shutdown(&self) {
        self.as_ref().shutdown().await;
    }
}

impl LiveProcess for NdjsonChannel {
    fn is_closed(&self) -> bool {
        NdjsonChannel::is_closed(self)
    }

    fn is_writable(&self) -> bool {
        NdjsonChannel::is_writable(self)
    }

    fn pid(&self) -> Option<u32> {
        NdjsonChannel::pid(self)
    }

    fn abort_and_kill_sync(&self) {
        NdjsonChannel::abort_and_kill_sync(self);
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

    /// 单锁同时获取当前连接与其安装代号，减少高频流式路由的重复加锁。
    pub(crate) async fn get_with_gen(&self) -> Option<(Arc<T>, u64)> {
        let guard = self.inner.lock().await;
        guard
            .conn
            .as_ref()
            .map(|conn| (Arc::clone(conn), guard.generation))
    }

    pub(crate) async fn get_alive(&self) -> Option<Arc<T>> {
        self.inner
            .lock()
            .await
            .conn
            .as_ref()
            .filter(|c| !c.is_closed() && c.is_writable())
            .cloned()
    }

    /// 持槽锁原子核对连接存活且可写并绑定指定活跃轮次 `turn_gen`，防 `warm_up()` 替换连接后把打断发错目标或对 `BrokenPipe` 通道误判存活（V50-101）。
    pub(crate) async fn get_alive_for_turn(
        &self,
        flags: &TurnFlags,
        turn_gen: u64,
    ) -> Option<Arc<T>> {
        let guard = self.inner.lock().await;
        let conn = guard
            .conn
            .as_ref()
            .filter(|conn| !conn.is_closed() && conn.is_writable())?;
        (flags.current_for_conn(guard.generation) == Some(turn_gen)).then(|| Arc::clone(conn))
    }

    /// 持槽锁原子摘除绑定到指定活跃轮次 `turn_gen` 的连接（不论是否已关闭），供打断强停收尾使用。
    pub(crate) async fn take_for_turn(
        &self,
        flags: &TurnFlags,
        turn_gen: u64,
    ) -> Option<DetachedConn<T>> {
        let mut guard = self.inner.lock().await;
        if flags.current_for_conn(guard.generation) != Some(turn_gen) {
            return None;
        }
        let generation = guard.generation;
        guard
            .conn
            .take()
            .map(|conn| DetachedConn { conn, generation })
    }

    /// 摘除并关停绑定到指定活跃轮次 `turn_gen` 的连接；未命中时返回 `false`。
    pub(crate) async fn detach_for_turn_and_shutdown(
        &self,
        flags: &TurnFlags,
        turn_gen: u64,
        events: &mpsc::UnboundedSender<DriverEvent>,
    ) -> bool {
        let Some(detached) = self.take_for_turn(flags, turn_gen).await else {
            return false;
        };
        self.shutdown_detached(detached, events, flags).await;
        true
    }

    /// 先摘槽并释放槽锁，再等待进程回收，期间 `get_alive` / `is_current` 不被阻塞。
    pub(crate) async fn shutdown(&self) {
        let conn = self.inner.lock().await.conn.take();
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }

    /// 供 `Drop` 兜底路径同步摘槽并强杀仍未回收的进程组；
    /// 槽位已由 `stop()` / `detach_*` / `on_conn_closed` 摘空时直接返回 `None`，绝不误杀已复用 PID。
    pub(crate) fn abort_and_kill_sync(&self, blocking: bool) -> Option<Arc<T>> {
        let conn = if blocking {
            self.inner.blocking_lock().conn.take()
        } else {
            self.inner.try_lock().ok()?.conn.take()
        }?;
        conn.abort_and_kill_sync();
        Some(conn)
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

    /// 回收已摘除的常驻连接；在槽锁内原子核对无新连接取代该代号并广播进程离线，杜绝与 `alive: true` 乱序竞态。
    pub(crate) async fn shutdown_detached(
        &self,
        detached: DetachedConn<T>,
        events: &mpsc::UnboundedSender<DriverEvent>,
        flags: &TurnFlags,
    ) {
        detached.conn.shutdown().await;
        let guard = self.inner.lock().await;
        if guard.conn.is_none() && guard.generation == detached.generation && !flags.is_stopped() {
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
    pub(crate) async fn bind_turn(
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

    /// 在未停机且连接存活前提下安装新连接并在槽锁内原子广播 `ProcessStateChanged { alive: true }`，
    /// 若被替换的旧连接仍绑定活跃轮次，先行收尾防止旧轮次孤儿化锁死后续轮次。
    pub(crate) async fn install_and_notify(
        &self,
        conn: Arc<T>,
        flags: &TurnFlags,
        events: &mpsc::UnboundedSender<DriverEvent>,
    ) -> Result<(), ProviderError> {
        let (replaced, orphaned_turn) = {
            let mut guard = self.inner.lock().await;
            if flags.is_stopped() {
                drop(guard);
                conn.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            if conn.is_closed() || !conn.is_writable() {
                drop(guard);
                conn.shutdown().await;
                return Err(ProviderError::Process("底层常驻连接在安装前已关闭".into()));
            }
            let old_gen = guard.generation;
            let orphaned = guard
                .conn
                .as_ref()
                .and_then(|_| flags.current_and_cancelled_for_conn(old_gen))
                .and_then(|(turn_gen, _)| flags.finish_turn(turn_gen));
            guard.generation = guard.generation.wrapping_add(1);
            let old = guard.conn.replace(conn);
            if let Some(cancelled) = orphaned {
                let error = (!cancelled).then(|| {
                    ErrorPayload::new(ErrorCode::AgentExited, "底层常驻连接已被新连接替换")
                });
                crate::session_kit::emit_turn_finished(
                    events, cancelled, false, cancelled, error, None,
                );
            }
            let _ = events.send(DriverEvent::ProcessStateChanged { alive: true });
            (old, orphaned)
        };
        let _ = orphaned_turn;
        if let Some(old) = replaced {
            old.shutdown().await;
        }
        Ok(())
    }

    pub(crate) async fn process_status(&self) -> DriverProcessStatus {
        let guard = self.inner.lock().await;
        match guard.conn.as_ref() {
            Some(live) if !live.is_closed() && live.is_writable() => DriverProcessStatus {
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
        let detail = append_stderr_detail("底层常驻进程意外退出", &stderr);
        let error = (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, detail));
        finish_turn(turn_gen, cancelled, error).await;
    }
    slot.shutdown_detached(detached, closed.events, closed.flags)
        .await;
    true
}
