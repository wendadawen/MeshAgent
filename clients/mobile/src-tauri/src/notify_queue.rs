//! 移动端原生通知有界串行队列：
//! - 有界通道 + 显式关停信号打破 `AppHandle` 强引用环；
//! - `ShowGate` 原子登记与撤回代际，彻底消除入队/消费间被撤回后的僵尸通知复活；
//! - 等待展示回执强制有界超时，避免阻塞或丢回执导致消费循环永挂。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mesh_connector::notify::{
    FIRST_NOTIFICATION_ID, NotificationPayload, NotifyEngine, NotifyTarget, TAP_ACTION_ID,
};
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::show_notification;

const QUEUE_CAP: usize = 256;
const SHOW_ACK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShowOutcome {
    Shown,
    Suppressed,
    Failed,
}

struct ShowTask {
    id: Option<i32>,
    token: u64,
    payload: NotificationPayload,
    context: &'static str,
    done: oneshot::Sender<ShowOutcome>,
}

enum NotifyOp {
    Show(ShowTask),
    RefreshSummaries {
        updates: Vec<(i32, u64, u64, NotificationPayload)>,
    },
    RemoveActive {
        ids: Vec<i32>,
    },
}

#[derive(Default)]
struct ShowGate {
    next_token: u64,
    live_tokens: HashMap<i32, u64>,
    latest_refresh_seq: HashMap<i32, u64>,
    failed_tokens: HashMap<i32, u64>,
    pending_removes: HashSet<i32>,
    closed: bool,
}

impl ShowGate {
    fn alloc_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.next_token
    }

    fn invalidate(&mut self, ids: &[i32]) {
        for id in ids {
            self.live_tokens.remove(id);
            self.latest_refresh_seq.remove(id);
            self.failed_tokens.remove(id);
        }
    }

    fn remove_if_token(&mut self, id: i32, token: u64) -> bool {
        if self.live_tokens.get(&id) == Some(&token) {
            self.live_tokens.remove(&id);
            self.latest_refresh_seq.remove(&id);
            self.failed_tokens.remove(&id);
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
pub struct MobileNotifyQueue {
    tx: mpsc::Sender<NotifyOp>,
    gate: Arc<Mutex<ShowGate>>,
    wake: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
}

impl MobileNotifyQueue {
    fn start(
        run_show: impl FnMut(Option<i32>, NotificationPayload, &'static str) -> bool + Send + 'static,
        run_remove: impl FnMut(Vec<i32>) + Send + 'static,
    ) -> (Self, tauri::async_runtime::JoinHandle<()>) {
        let show_fn = Arc::new(Mutex::new(run_show));
        let remove_fn = Arc::new(Mutex::new(run_remove));
        let gate = Arc::new(Mutex::new(ShowGate::default()));
        let wake = Arc::new(Notify::new());
        let (tx, mut rx) = mpsc::channel::<NotifyOp>(QUEUE_CAP);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let worker_gate = Arc::clone(&gate);
        let worker_wake = Arc::clone(&wake);
        let join = tauri::async_runtime::spawn(async move {
            loop {
                drain_pending_removes(&worker_gate, &remove_fn).await;
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            drain_pending_removes(&worker_gate, &remove_fn).await;
                            break;
                        }
                    }
                    _ = worker_wake.notified() => {
                        drain_pending_removes(&worker_gate, &remove_fn).await;
                    }
                    maybe_op = rx.recv() => {
                        let Some(op) = maybe_op else {
                            drain_pending_removes(&worker_gate, &remove_fn).await;
                            break;
                        };
                        drain_pending_removes(&worker_gate, &remove_fn).await;
                        match op {
                            NotifyOp::Show(task) => {
                                handle_show_op(&worker_gate, &show_fn, &remove_fn, task).await;
                            }
                            NotifyOp::RefreshSummaries { updates } => {
                                handle_refresh_op(&worker_gate, &show_fn, &remove_fn, updates).await;
                            }
                            NotifyOp::RemoveActive { ids } => {
                                let remove_fn = Arc::clone(&remove_fn);
                                let _ = tokio::task::spawn_blocking(move || {
                                    remove_fn.lock().unwrap_or_else(PoisonError::into_inner)(ids);
                                })
                                .await;
                            }
                        }
                    }
                }
            }
        });

        (
            Self {
                tx,
                gate,
                wake,
                shutdown_tx,
            },
            join,
        )
    }

    pub fn spawn(app: AppHandle) -> Self {
        let show_app = app.clone();
        let remove_app = app;
        let (queue, _join) = Self::start(
            move |id, payload, context| show_notification(&show_app, id, payload, context),
            move |ids| {
                if let Err(err) = remove_app.notification().remove_active(ids) {
                    tracing::debug!("撤回移动端通知失败: {err}");
                }
            },
        );
        queue
    }

    /// 显式关闭消费任务并清空可见令牌表，打破 `AppHandle` 托管状态与消费任务间的强引用环。
    pub fn shutdown(&self) {
        {
            let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            gate.closed = true;
            gate.live_tokens.clear();
            gate.latest_refresh_seq.clear();
            gate.failed_tokens.clear();
        }
        let _ = self.shutdown_tx.send(true);
        self.wake.notify_one();
    }

    fn enqueue_remove_locked(&self, gate: &mut ShowGate, ids: Vec<i32>) {
        if ids.is_empty() {
            return;
        }
        gate.invalidate(&ids);
        if gate.closed {
            return;
        }
        if let Err(err) = self.tx.try_send(NotifyOp::RemoveActive { ids }) {
            let overflow_ids = match err {
                mpsc::error::TrySendError::Full(NotifyOp::RemoveActive { ids })
                | mpsc::error::TrySendError::Closed(NotifyOp::RemoveActive { ids }) => ids,
                _ => return,
            };
            gate.pending_removes.extend(overflow_ids);
            self.wake.notify_one();
        }
    }

    // 与槽位登记保持 gate → engine 的同一锁序。先消费当前 ID，禁止旧点击在解锁后清掉复用槽。
    pub(super) fn consume_click(
        &self,
        engine: &NotifyEngine,
        id: i32,
        has_hub: impl Fn(&str) -> bool,
    ) -> Option<NotifyTarget> {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        gate.invalidate(&[id]);
        engine.resolve_click(TAP_ACTION_ID, Some(id), has_hub)
    }

    pub(super) fn enqueue_remove(&self, ids: Vec<i32>) {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.enqueue_remove_locked(&mut gate, ids);
    }

    pub(super) fn enqueue_refresh(&self, updates: Vec<(i32, NotificationPayload)>) {
        let live: Vec<(i32, u64, u64, NotificationPayload)> = {
            let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            if gate.closed {
                return;
            }
            updates
                .into_iter()
                .filter_map(|(id, payload)| {
                    let token = *gate.live_tokens.get(&id)?;
                    if gate.failed_tokens.get(&id) == Some(&token) {
                        return None;
                    }
                    let rseq = gate.alloc_token();
                    gate.latest_refresh_seq.insert(id, rseq);
                    Some((id, token, rseq, payload))
                })
                .collect()
        };
        if live.is_empty() {
            return;
        }
        if let Err(err) = self
            .tx
            .try_send(NotifyOp::RefreshSummaries { updates: live })
        {
            tracing::debug!("移动端汇总通知刷新入队失败（队列繁忙或已关闭）: {err}");
        }
    }

    /// 清理未成功展示的登记项：仅在 `remove_if_token` 命中时，于持有 `gate` 锁的临界区内
    /// 注销 `engine`（严格保持 `gate -> engine` 单向锁序）；复用槽位或超时在途时同步补撤卡片。
    fn cleanup_show_failure(&self, engine: &NotifyEngine, id: i32, token: u64, force_remove: bool) {
        let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if gate.remove_if_token(id, token) {
            engine.unregister_sent_target(id);
            if force_remove {
                self.enqueue_remove_locked(&mut gate, vec![id]);
            }
        }
    }

    /// 异步上下文先 `try_reserve` 确认通道余量，再原子绑定 `register_sent_target` 与可见令牌，
    /// 避免队列满时误淘汰健康旧通知；等待展示回执强制有界超时并补撤在途孤儿卡片。
    pub(super) async fn deliver_with_timeout(
        &self,
        engine: &NotifyEngine,
        mut payload: NotificationPayload,
        context: &'static str,
        timeout: Duration,
    ) -> bool {
        let Ok(permit) = self.tx.try_reserve() else {
            tracing::warn!("移动端通知队列已满或已关闭，放弃本次弹窗");
            return false;
        };
        let (done, rx) = oneshot::channel();
        let (id, token) = {
            let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            if gate.closed {
                return false;
            }
            let (id, token) = match payload.target.take() {
                Some(target) => {
                    let Some((id, evicted)) = engine.register_sent_target(target) else {
                        tracing::debug!("汇总目标关联请求已清空，跳过移动端通知弹窗");
                        return false;
                    };
                    if !evicted.is_empty() {
                        self.enqueue_remove_locked(&mut gate, evicted);
                    }
                    if id < FIRST_NOTIFICATION_ID {
                        tracing::debug!(id, "跳过非法移动端通知 ID");
                        return false;
                    }
                    let token = gate.alloc_token();
                    gate.live_tokens.insert(id, token);
                    gate.latest_refresh_seq.remove(&id);
                    gate.failed_tokens.remove(&id);
                    (Some(id), token)
                }
                None => (None, 0),
            };
            permit.send(NotifyOp::Show(ShowTask {
                id,
                token,
                payload,
                context,
                done,
            }));
            (id, token)
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(ShowOutcome::Shown)) => {
                if let Some(id) = id {
                    let gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
                    if gate.live_tokens.get(&id) == Some(&token) {
                        engine.confirm_display(id);
                    }
                }
                true
            }
            Ok(Ok(ShowOutcome::Suppressed)) => false,
            Ok(Ok(ShowOutcome::Failed)) => {
                if let Some(id) = id {
                    self.cleanup_show_failure(engine, id, token, true);
                }
                false
            }
            Ok(Err(_)) | Err(_) => {
                if let Some(id) = id {
                    self.cleanup_show_failure(engine, id, token, true);
                }
                tracing::warn!("等待移动端通知展示回执超时或通道关闭，已回收并补撤登记项");
                false
            }
        }
    }

    pub(super) async fn deliver_async(
        &self,
        engine: &NotifyEngine,
        payload: NotificationPayload,
        context: &'static str,
    ) -> bool {
        self.deliver_with_timeout(engine, payload, context, SHOW_ACK_TIMEOUT)
            .await
    }
}

async fn drain_pending_removes<F>(gate: &Arc<Mutex<ShowGate>>, remove_fn: &Arc<Mutex<F>>)
where
    F: FnMut(Vec<i32>) + Send + 'static,
{
    let mut ids: Vec<i32> = {
        let mut g = gate.lock().unwrap_or_else(PoisonError::into_inner);
        g.pending_removes.drain().collect()
    };
    if ids.is_empty() {
        return;
    }
    ids.sort_unstable();
    let remove_fn = Arc::clone(remove_fn);
    let _ = tokio::task::spawn_blocking(move || {
        remove_fn.lock().unwrap_or_else(PoisonError::into_inner)(ids);
    })
    .await;
}

async fn handle_show_op<F, R>(
    gate: &Arc<Mutex<ShowGate>>,
    show_fn: &Arc<Mutex<F>>,
    remove_fn: &Arc<Mutex<R>>,
    task: ShowTask,
) where
    F: FnMut(Option<i32>, NotificationPayload, &'static str) -> bool + Send + 'static,
    R: FnMut(Vec<i32>) + Send + 'static,
{
    let ShowTask {
        id,
        token,
        payload,
        context,
        done,
    } = task;
    if let Some(id) = id {
        let still_live = gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .live_tokens
            .get(&id)
            == Some(&token);
        if !still_live {
            let _ = done.send(ShowOutcome::Suppressed);
            return;
        }
    }
    let show_fn = Arc::clone(show_fn);
    let ok = tokio::task::spawn_blocking(move || {
        show_fn.lock().unwrap_or_else(PoisonError::into_inner)(id, payload, context)
    })
    .await
    .unwrap_or(false);
    let outcome = if ok {
        if let Some(id) = id {
            let still_live = gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .live_tokens
                .get(&id)
                == Some(&token);
            if !still_live {
                let remove_fn = Arc::clone(remove_fn);
                let _ = tokio::task::spawn_blocking(move || {
                    remove_fn.lock().unwrap_or_else(PoisonError::into_inner)(vec![id]);
                })
                .await;
                ShowOutcome::Suppressed
            } else {
                ShowOutcome::Shown
            }
        } else {
            ShowOutcome::Shown
        }
    } else {
        if let Some(id) = id {
            let mut g = gate.lock().unwrap_or_else(PoisonError::into_inner);
            if g.live_tokens.get(&id) == Some(&token) {
                g.latest_refresh_seq.remove(&id);
                g.failed_tokens.insert(id, token);
            }
        }
        ShowOutcome::Failed
    };
    let _ = done.send(outcome);
}

async fn handle_refresh_op<F, R>(
    gate: &Arc<Mutex<ShowGate>>,
    show_fn: &Arc<Mutex<F>>,
    remove_fn: &Arc<Mutex<R>>,
    updates: Vec<(i32, u64, u64, NotificationPayload)>,
) where
    F: FnMut(Option<i32>, NotificationPayload, &'static str) -> bool + Send + 'static,
    R: FnMut(Vec<i32>) + Send + 'static,
{
    if updates.is_empty() {
        return;
    }
    let gate = Arc::clone(gate);
    let show_fn = Arc::clone(show_fn);
    let remove_fn = Arc::clone(remove_fn);
    let _ = tokio::task::spawn_blocking(move || {
        let mut f = show_fn.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, token, rseq, payload) in updates {
            let is_current = {
                let g = gate.lock().unwrap_or_else(PoisonError::into_inner);
                g.live_tokens.get(&id) == Some(&token)
                    && g.latest_refresh_seq.get(&id) == Some(&rseq)
                    && g.failed_tokens.get(&id) != Some(&token)
            };
            if is_current && f(Some(id), payload, "刷新汇总通知失败") {
                let still_live = gate
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .live_tokens
                    .get(&id)
                    == Some(&token);
                if !still_live {
                    remove_fn.lock().unwrap_or_else(PoisonError::into_inner)(vec![id]);
                }
            }
        }
    })
    .await;
}

#[cfg(test)]
#[path = "notify_queue_tests.rs"]
mod tests;
