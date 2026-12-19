//! 桌面端与移动端共用的桥接契约、异步无阻塞 Hub 操作门面与连接事件转发循环。

mod batch;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, EventEnvelope, Reply};
use serde::Serialize;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::notify::NotifyTarget;
use crate::pool::HubPool;
use crate::store::FileHubStore;
use crate::traits::{ConnectionState, HubEntry, HubEvent, HubNetworkPatch};

/// 推给前端的统一 Tauri 事件通道名（桌面端与移动端共用）。
pub const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";
/// 跨桥推送网页画面的最小节拍（≤ ~22fps）：WebView 慢于源帧率时由 `FrameSlots` 在 Rust 侧自动丢弃中间旧帧，绝不打爆 JS 主线程。
const FRAME_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(45);

/// 前端连接状态 DTO 与核心 [`ConnectionState`] 共享同一线协议定义，避免镜像枚举漂移。
pub type HubConnectionStateDto = ConnectionState;

/// 推给前端的统一桥接事件（桌面端与移动端共享同一线协议）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeEventDto {
    #[serde(rename_all = "camelCase")]
    StateChanged {
        hub_id: String,
        connection: ConnectionState,
    },
    #[serde(rename_all = "camelCase")]
    Envelope {
        hub_id: String,
        envelope: EventEnvelope,
    },
    #[serde(rename_all = "camelCase")]
    EnvelopeBatch {
        hub_id: String,
        envelopes: Vec<EventEnvelope>,
    },
    #[serde(rename_all = "camelCase")]
    NotificationClicked { target: NotifyTarget },
    #[serde(rename_all = "camelCase")]
    StreamLagged {
        #[serde(skip_serializing_if = "Option::is_none")]
        hub_id: Option<String>,
    },
}

/// 按 `hub_id` 合并覆盖的改名写盘队列：连续改名或慢盘期间只保留各 Hub 最新名称，永不因满队列静默丢弃。
#[derive(Default)]
struct NameSyncQueue {
    pending: StdMutex<HashMap<String, String>>,
    closed: AtomicBool,
    notify: Notify,
}

impl NameSyncQueue {
    fn push(&self, hub_id: String, name: String) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(hub_id, name);
        self.notify.notify_one();
    }

    fn remove(&self, hub_id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(hub_id);
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn pop(&self) -> Option<(String, String)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let next = {
                let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                guard
                    .keys()
                    .next()
                    .cloned()
                    .and_then(|key| guard.remove(&key).map(|name| (key, name)))
            };
            if let Some(item) = next {
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

/// 桌面端与移动端共享的 Hub 操作门面：所有本地文件读写与 fsync 统一下放到 `spawn_blocking`，绝不阻塞异步事件循环。
#[derive(Clone)]
pub struct HubClient {
    pub pool: Arc<HubPool>,
    pub hubs: Arc<FileHubStore>,
}

impl HubClient {
    pub fn new(pool: Arc<HubPool>, hubs: Arc<FileHubStore>) -> Self {
        Self { pool, hubs }
    }

    async fn run_store<T, E, F>(&self, op: F) -> Result<T, ErrorPayload>
    where
        T: Send + 'static,
        E: Into<ErrorPayload> + Send + 'static,
        F: FnOnce(&FileHubStore) -> Result<T, E> + Send + 'static,
    {
        let store = Arc::clone(&self.hubs);
        tokio::task::spawn_blocking(move || op(&store))
            .await
            .map_err(|err| ErrorPayload::new(ErrorCode::HubStore, format!("存储任务异常: {err}")))?
            .map_err(Into::into)
    }

    pub async fn list_hubs(&self) -> Result<Vec<HubEntry>, ErrorPayload> {
        self.run_store(|store| {
            store
                .list()
                .map(|hubs| hubs.iter().map(HubEntry::from).collect())
        })
        .await
    }

    /// 用配对码添加 Hub 并落盘；未显式传入设备名时在阻塞线程池中解析默认名称。
    pub async fn pair_hub<F>(
        &self,
        code: &str,
        device_name: Option<&str>,
        fallback_name: F,
    ) -> Result<HubEntry, ErrorPayload>
    where
        F: FnOnce() -> String + Send + 'static,
    {
        let link_name = match device_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => name.to_owned(),
            None => tokio::task::spawn_blocking(fallback_name)
                .await
                .unwrap_or_else(|_| "MeshAgent Link".to_owned()),
        };
        let hub = self.pool.pair(code, &link_name).await?;
        let entry = HubEntry::from(&hub);
        self.run_store(move |store| store.save(&hub)).await?;
        Ok(entry)
    }

    pub async fn remove_hub(&self, hub_id: &str) -> Result<(), ErrorPayload> {
        let guard = self.pool.lock_hub(hub_id).await;
        self.pool.stop_hub_locked(hub_id, true).await;
        let id = hub_id.to_owned();
        // 即使调用方取消等待，也要持锁到阻塞线程完成删除，不能让后续连接读到旧配置。
        self.run_store(move |store| {
            let _guard = guard;
            store.remove(&id)
        })
        .await
    }

    pub async fn update_hub_network(
        &self,
        hub_id: &str,
        patch: HubNetworkPatch,
    ) -> Result<HubEntry, ErrorPayload> {
        let _guard = self.pool.lock_hub(hub_id).await;
        let id = hub_id.to_owned();
        let entry = self
            .run_store(move |store| store.update_network(&id, patch))
            .await?;
        self.pool.update_network_locked(&entry).await;
        Ok(entry)
    }

    pub async fn connect(&self, hub_id: &str) -> Result<(), ErrorPayload> {
        let _guard = self.pool.lock_hub(hub_id).await;
        let id = hub_id.to_owned();
        let hub = self
            .run_store(move |store| {
                store
                    .list()
                    .map_err(ErrorPayload::from)?
                    .into_iter()
                    .find(|hub| hub.hub_id == id)
                    .ok_or_else(|| ErrorPayload::from(ErrorCode::HubNotFound))
            })
            .await?;
        self.pool.connect_locked(hub).await;
        Ok(())
    }

    pub async fn disconnect(&self, hub_id: &str) -> Result<(), ErrorPayload> {
        Ok(self.pool.disconnect(hub_id).await?)
    }

    pub async fn hub_state(&self, hub_id: &str) -> ConnectionState {
        self.pool
            .state(hub_id)
            .await
            .unwrap_or(ConnectionState::Disconnected { reason: None })
    }

    /// 发送协议指令；若返回了最新 Hub 设置，则在后台阻塞线程池同步本地 Hub 名称而不阻断返回。
    pub async fn send_command(
        &self,
        hub_id: &str,
        command: Command,
    ) -> Result<Reply, ErrorPayload> {
        let reply = self.pool.send_command(hub_id, command).await?;
        if let Reply::HubSettings(ref settings) = reply {
            let id = hub_id.to_owned();
            let name = settings.name.clone();
            if let Err(err) = self
                .run_store(move |store| store.sync_hub_name(&id, &name))
                .await
            {
                tracing::warn!(hub = %hub_id, "同步 Hub 设置名称失败: {err}");
            }
        }
        Ok(reply)
    }

    pub async fn has_pinned_hub(&self, hub_id: &str, pub_key: &str) -> Result<bool, ErrorPayload> {
        let id = hub_id.to_owned();
        let key = pub_key.to_owned();
        self.run_store(move |store| store.has_pinned_hub(&id, &key))
            .await
    }
}

/// 保证 `run_event_forwarder` 被取消或提前返回时回收后台改名写盘任务，杜绝泄漏与强引用驻留。
struct NameSyncGuard {
    queue: Arc<NameSyncQueue>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for NameSyncGuard {
    fn drop(&mut self) {
        self.queue.close();
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

/// 统一桥接事件转发循环：消费 `HubPool` 事件并异步无阻塞同步变更后的 Hub 名称；
/// 当广播通道发生 `Lagged` 时，发出 `StreamLagged` 并重推所有 Hub 的最新 `StateChanged` 快照以消除失步。
pub async fn run_event_forwarder<F>(pool: Arc<HubPool>, hubs: Arc<FileHubStore>, mut emit: F)
where
    F: FnMut(BridgeEventDto) + Send,
{
    let mut input = batch::BridgeInput::new(pool.subscribe());
    // 消费者不能自己保活广播发送端；最后一个 Link 释放后靠 Closed 唤醒并退出。
    let frames = Arc::clone(&pool.frames);
    let owner = Arc::downgrade(&pool);
    drop(pool);
    let mut synced_names: HashMap<String, String> = HashMap::new();
    let mut active_hubs: HashSet<String> = HashSet::new();
    // 按 hub_id 合并覆盖的串行写盘队列，连续改名绝不丢弃最新名称；仅在落盘成功后才记录已同步名称。
    let sync_queue = Arc::new(NameSyncQueue::default());
    let sync_worker_queue = Arc::clone(&sync_queue);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<(String, String)>(64);
    let sync_store = Arc::clone(&hubs);
    let sync_worker = tokio::spawn(async move {
        while let Some((id, name)) = sync_worker_queue.pop().await {
            let store = Arc::clone(&sync_store);
            let id_save = id.clone();
            let name_save = name.clone();
            match tokio::task::spawn_blocking(move || store.sync_hub_name(&id_save, &name_save))
                .await
            {
                Ok(Ok(_)) => {
                    let _ = ack_tx.try_send((id, name));
                }
                Ok(Err(err)) => tracing::warn!("同步 Hub 名称失败: {err}"),
                Err(err) => tracing::warn!("同步 Hub 名称任务异常退出: {err}"),
            }
        }
    });
    let mut sync_guard = NameSyncGuard {
        queue: Arc::clone(&sync_queue),
        worker: Some(sync_worker),
    };
    let sync_and_emit_state = |hub_id: String,
                               state: ConnectionState,
                               synced_names: &mut HashMap<String, String>,
                               active_hubs: &mut HashSet<String>,
                               emit: &mut F| {
        if matches!(state, ConnectionState::Disconnected { .. }) {
            active_hubs.remove(&hub_id);
            synced_names.remove(&hub_id);
            sync_queue.remove(&hub_id);
        } else {
            active_hubs.insert(hub_id.clone());
        }
        if let ConnectionState::Connected { ref server, .. } = state
            && synced_names.get(&hub_id).map(String::as_str) != Some(server.name.as_str())
        {
            sync_queue.push(hub_id.clone(), server.name.clone());
        }
        emit(BridgeEventDto::StateChanged {
            hub_id,
            connection: state,
        });
    };
    let mut next_frame_at: Option<Instant> = None;
    loop {
        while let Ok((id, name)) = ack_rx.try_recv() {
            if active_hubs.contains(&id) {
                synced_names.insert(id, name);
            }
        }
        let frame_ready = next_frame_at.is_none_or(|at| Instant::now() >= at);
        if frame_ready {
            next_frame_at = None;
        }
        let frame_cooldown = async {
            if let Some(at) = next_frame_at {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let event = tokio::select! {
            biased;
            Some((id, name)) = ack_rx.recv() => {
                if active_hubs.contains(&id) {
                    synced_names.insert(id, name);
                }
                continue;
            }
            ev = input.recv() => match ev {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "桥接事件流滞后，通知前端重载并重推连接快照");
                    let Some(pool) = owner.upgrade() else { break };
                    // 先建立新的广播接收边界再拍快照，杜绝快照前积压的旧 Connected(旧seq) 晚到覆写新快照触发误清空。
                    input = batch::BridgeInput::new(pool.subscribe());
                    emit(BridgeEventDto::StreamLagged { hub_id: None });
                    let snapshots = pool.snapshot_states();
                    let live_ids: HashSet<&str> = snapshots.iter().map(|(id, _)| id.as_str()).collect();
                    let vanished: Vec<String> = active_hubs
                        .iter()
                        .filter(|id| !live_ids.contains(id.as_str()))
                        .cloned()
                        .collect();
                    for hub_id in vanished {
                        sync_and_emit_state(
                            hub_id,
                            ConnectionState::Disconnected { reason: None },
                            &mut synced_names,
                            &mut active_hubs,
                            &mut emit,
                        );
                    }
                    for (hub_id, state) in snapshots {
                        sync_and_emit_state(
                            hub_id,
                            state,
                            &mut synced_names,
                            &mut active_hubs,
                            &mut emit,
                        );
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            (hub_id, envelope) = frames.recv(), if frame_ready => {
                next_frame_at = Some(Instant::now() + FRAME_EMIT_MIN_INTERVAL);
                emit(BridgeEventDto::Envelope { hub_id, envelope });
                continue;
            }
            _ = frame_cooldown, if !frame_ready => {
                next_frame_at = None;
                continue;
            }
        };
        match event {
            HubEvent::StateChanged { hub_id, state } => {
                sync_and_emit_state(
                    hub_id,
                    state,
                    &mut synced_names,
                    &mut active_hubs,
                    &mut emit,
                );
            }
            HubEvent::Envelope { hub_id, envelope } => {
                emit(input.batch(hub_id, envelope).await);
            }
            HubEvent::StreamLagged { hub_id, .. } => {
                emit(BridgeEventDto::StreamLagged {
                    hub_id: Some(hub_id),
                });
            }
        }
    }
    sync_queue.close();
    if let Some(worker) = sync_guard.worker.take() {
        let _ = worker.await;
    }
}

#[cfg(test)]
#[path = "bridge/tests.rs"]
mod tests;
