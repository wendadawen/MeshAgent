//! 桌面端与移动端共用的桥接契约、异步无阻塞 Hub 操作门面与连接事件转发循环。

mod batch;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use mesh_protocol::{Command, ErrorCode, ErrorPayload, EventEnvelope, Reply};
use serde::Serialize;

use crate::diagnose::{NetworkDiagnostics, diagnose_hub_with_pool};
use crate::notify::NotifyTarget;
use crate::pool::HubPool;
use crate::store::FileHubStore;
use crate::traits::{ConnectionState, HubEntry, HubEvent, HubNetworkPatch};

/// 推给前端的统一 Tauri 事件通道名（桌面端与移动端共用）。
pub const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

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
        #[serde(skip_serializing_if = "Option::is_none")]
        latest_seq: Option<u64>,
    },
}

/// 桌面端与移动端共享的 Hub 操作门面：所有本地文件读写与 fsync 统一下放到 `spawn_blocking`，绝不阻塞异步事件循环。
#[derive(Clone)]
pub struct HubClient {
    pub pool: Arc<HubPool>,
    hubs: Arc<FileHubStore>,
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

    /// 只规范化系统提供的默认设备名，用户指定的名称按原有规则校验。
    pub async fn resolve_link_name(
        device_name: Option<&str>,
        fallback: impl FnOnce() -> String + Send + 'static,
    ) -> String {
        if let Some(name) = device_name.map(str::trim).filter(|s| !s.is_empty()) {
            return name.to_owned();
        }
        let name = tokio::task::spawn_blocking(fallback)
            .await
            .unwrap_or_default();
        let name = name.trim();
        if name.is_empty() || mesh_transport::has_forbidden_name_char(name) {
            return "MeshAgent Link".into();
        }
        name.chars()
            .take(mesh_transport::LINK_NAME_MAX_CHARS)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    /// 用配对码添加 Hub 并落盘；未显式传入设备名时在阻塞线程池中解析默认名称。
    /// 落盘前持有 per-hub 生命周期锁并停掉同 `hub_id` 非 `Connected` 旧槽位，防止旧凭证连接继续重连污染。
    pub async fn pair_hub(
        &self,
        code: &str,
        device_name: Option<&str>,
        fallback_name: impl FnOnce() -> String + Send + 'static,
    ) -> Result<HubEntry, ErrorPayload> {
        let link_name = Self::resolve_link_name(device_name, fallback_name).await;
        let (hub, guard, channel) = self.pool.pair_guarded(code, &link_name).await?;
        self.persist_paired_hub(hub, guard, channel).await
    }

    /// 凭同机私有目录密钥一键直连配对本机 Hub，持防重入守卫直至完成落盘，避免并发签发重复 Link 或踢断 `Connecting` 槽位。
    pub async fn pair_local_hub(
        &self,
        name: &str,
        node_id: &str,
        hub_pub_key: &str,
        lan_url: &str,
        secret: &str,
        link_name: &str,
    ) -> Result<HubEntry, ErrorPayload> {
        let (hub, pair_guard, channel) = self
            .pool
            .pair_local_guarded(name, node_id, hub_pub_key, lan_url, secret, link_name)
            .await?;
        self.persist_paired_hub(hub, pair_guard, channel).await
    }

    async fn persist_paired_hub(
        &self,
        hub: crate::traits::HubConfig,
        guard: tokio::sync::OwnedMutexGuard<()>,
        channel: Box<dyn mesh_transport::Channel>,
    ) -> Result<HubEntry, ErrorPayload> {
        self.pool.stop_hub_locked(&hub.hub_id, true).await;
        // 即使调用方取消等待，也要将槽位锁移入阻塞任务直至完成落盘。
        self.run_store(move |store| {
            let _guard = guard;
            let (saved, previous) = store.save(&hub)?;
            let entry = HubEntry::from(&saved);
            if let Some(token) = saved.token {
                tokio::spawn(crate::conn::pair::confirm_saved(channel, token, previous));
            }
            Ok::<_, crate::traits::ConnectorError>(entry)
        })
        .await
    }

    pub async fn remove_hub(&self, hub_id: &str) -> Result<(), ErrorPayload> {
        let guard = self.pool.lock_hub(hub_id).await;
        let pool = Arc::clone(&self.pool);
        let store = Arc::clone(&self.hubs);
        let id = hub_id.to_owned();
        // 即使调用方取消等待，也由后台任务持锁完成停槽与删除，防止连接池与磁盘分裂。
        tokio::spawn(async move {
            let _guard = guard;
            pool.stop_hub_locked(&id, true).await;
            tokio::task::spawn_blocking(move || store.remove(&id))
                .await
                .map_err(|err| {
                    ErrorPayload::new(ErrorCode::HubStore, format!("存储任务异常: {err}"))
                })?
                .map_err(Into::into)
        })
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::HubStore, format!("删除任务异常: {err}")))?
    }

    pub async fn update_hub_network(
        &self,
        hub_id: &str,
        patch: HubNetworkPatch,
    ) -> Result<HubEntry, ErrorPayload> {
        let guard = self.pool.lock_hub(hub_id).await;
        let pool = Arc::clone(&self.pool);
        let store = Arc::clone(&self.hubs);
        let id = hub_id.to_owned();
        // 即使调用方在 spawn_blocking 挂起点被取消，也由后台任务持锁完成落盘与连接池热更新。
        tokio::spawn(async move {
            let _guard = guard;
            let entry = tokio::task::spawn_blocking(move || store.update_network(&id, patch))
                .await
                .map_err(|err| {
                    ErrorPayload::new(ErrorCode::HubStore, format!("存储任务异常: {err}"))
                })??;
            pool.update_network_locked(&entry).await;
            Ok(entry)
        })
        .await
        .map_err(|err| ErrorPayload::new(ErrorCode::HubStore, format!("更新任务异常: {err}")))?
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

    /// 发送协议指令；若返回了最新 Hub 设置，则按单调修订号同步本地 Hub 名称，防止与事件转发乱序覆盖。
    pub async fn send_command(
        &self,
        hub_id: &str,
        command: Command,
    ) -> Result<Reply, ErrorPayload> {
        let reply = self.pool.send_command(hub_id, command).await?;
        if let Reply::HubSettings(_) = reply
            && let Some((rev, name)) = self.pool.latest_hub_name(hub_id)
        {
            let id = hub_id.to_owned();
            if let Err(err) = self
                .run_store(move |store| store.sync_hub_name_rev(&id, &name, rev))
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

    /// 并发探测指定 Hub 的 UDP 发现、局域网直连与中继连通性（零副作用，不干扰在线连接）。
    pub async fn diagnose_hub_network(
        &self,
        hub_id: &str,
    ) -> Result<NetworkDiagnostics, ErrorPayload> {
        let id = hub_id.to_owned();
        let hub = self
            .run_store(move |store| {
                store
                    .list()
                    .map_err(ErrorPayload::from)?
                    .into_iter()
                    .find(|item| item.hub_id == id)
                    .ok_or_else(|| ErrorPayload::from(ErrorCode::HubNotFound))
            })
            .await?;
        Ok(diagnose_hub_with_pool(&self.pool, hub).await)
    }
}

/// 单任务串行收敛 Hub 名称与动态局域网地址落盘：合并高频状态事件并按修订号防乱序覆盖。
enum SyncFailure {
    Name(String, String),
    LanUrls(String, Vec<String>),
}

#[derive(Default)]
struct PendingSync {
    names: HashMap<String, (u64, String)>,
    lan_urls: HashMap<String, Vec<String>>,
}

struct NameSyncWorker {
    pending: Arc<StdMutex<PendingSync>>,
    notify: Arc<tokio::sync::Notify>,
    failed_rx: tokio::sync::mpsc::UnboundedReceiver<SyncFailure>,
    task: tokio::task::JoinHandle<()>,
}

impl NameSyncWorker {
    fn spawn(store: Arc<FileHubStore>) -> Self {
        let pending = Arc::new(StdMutex::new(PendingSync::default()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (failed_tx, failed_rx) = tokio::sync::mpsc::unbounded_channel();
        let pending_bg = Arc::clone(&pending);
        let notify_bg = Arc::clone(&notify);
        let task = tokio::spawn(async move {
            loop {
                let notified = notify_bg.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let (names, lan_batch) = {
                    let mut guard = pending_bg.lock().unwrap_or_else(PoisonError::into_inner);
                    let names: Vec<_> = guard
                        .names
                        .drain()
                        .map(|(id, (rev, name))| (id, rev, name))
                        .collect();
                    let lan_batch: Vec<_> = guard.lan_urls.drain().collect();
                    (names, lan_batch)
                };
                if names.is_empty() && lan_batch.is_empty() {
                    notified.await;
                    continue;
                }
                for (id, rev, name) in names {
                    let (store, id_t, name_t) = (Arc::clone(&store), id.clone(), name.clone());
                    let res = tokio::task::spawn_blocking(move || {
                        store.sync_hub_name_rev(&id_t, &name_t, rev)
                    })
                    .await;
                    if !matches!(res, Ok(Ok(_))) {
                        tracing::warn!(hub = %id, "同步 Hub 名称失败: {res:?}");
                        let _ = failed_tx.send(SyncFailure::Name(id, name));
                    }
                }
                for (id, urls) in lan_batch {
                    let (store, id_t, urls_t) = (Arc::clone(&store), id.clone(), urls.clone());
                    let res = tokio::task::spawn_blocking(move || {
                        store.sync_hub_lan_urls(&id_t, &urls_t)
                    })
                    .await;
                    if !matches!(res, Ok(Ok(_))) {
                        tracing::warn!(hub = %id, "同步 Hub 局域网地址失败: {res:?}");
                        let _ = failed_tx.send(SyncFailure::LanUrls(id, urls));
                    }
                }
            }
        });
        Self {
            pending,
            notify,
            failed_rx,
            task,
        }
    }

    async fn recv_failure(&mut self) -> Option<SyncFailure> {
        self.failed_rx.recv().await
    }

    fn drain_failures(
        &mut self,
        synced_names: &mut HashMap<String, String>,
        synced_lan_urls: &mut HashMap<String, Vec<String>>,
    ) {
        while let Ok(failure) = self.failed_rx.try_recv() {
            apply_sync_failure(failure, synced_names, synced_lan_urls);
        }
    }

    fn enqueue(&self, hub_id: String, rev: u64, name: String) {
        let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if guard
            .names
            .get(&hub_id)
            .is_none_or(|(prev_rev, _)| rev >= *prev_rev)
        {
            guard.names.insert(hub_id, (rev, name));
            drop(guard);
            self.notify.notify_one();
        }
    }

    fn enqueue_lan_urls(&self, hub_id: String, urls: Vec<String>) {
        let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        guard.lan_urls.insert(hub_id, urls);
        drop(guard);
        self.notify.notify_one();
    }
}

fn apply_sync_failure(
    failure: SyncFailure,
    synced_names: &mut HashMap<String, String>,
    synced_lan_urls: &mut HashMap<String, Vec<String>>,
) {
    match failure {
        SyncFailure::Name(id, failed_name) => {
            if synced_names.get(&id).map(String::as_str) == Some(failed_name.as_str()) {
                synced_names.remove(&id);
            }
        }
        SyncFailure::LanUrls(id, failed_urls) => {
            if synced_lan_urls.get(&id) == Some(&failed_urls) {
                synced_lan_urls.remove(&id);
            }
        }
    }
}

impl Drop for NameSyncWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 统一桥接事件转发循环：消费 `HubPool` 事件并异步无阻塞同步变更后的 Hub 名称；
/// 当广播通道发生 `Lagged` 时，发出 `StreamLagged` 并重推所有 Hub 的最新 `StateChanged` 快照以消除失步。
pub async fn run_event_forwarder<F>(pool: Arc<HubPool>, hubs: Arc<FileHubStore>, mut emit: F)
where
    F: FnMut(BridgeEventDto) + Send,
{
    let mut input = batch::BridgeInput::new(pool.subscribe_stamped());
    // 消费者不能自己保活广播发送端；最后一个 Link 释放后靠 Closed 唤醒并退出。
    let owner = Arc::downgrade(&pool);
    drop(pool);
    let mut name_sync = NameSyncWorker::spawn(hubs);
    let mut synced_names: HashMap<String, String> = HashMap::new();
    let mut synced_lan_urls: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_slot_gens: HashMap<String, u64> = HashMap::new();
    let mut active_hubs: HashSet<String> = HashSet::new();
    let sync_and_emit_state = |hub_id: String,
                               slot_gen: Option<u64>,
                               state: ConnectionState,
                               name_sync: &mut NameSyncWorker,
                               synced_names: &mut HashMap<String, String>,
                               synced_lan_urls: &mut HashMap<String, Vec<String>>,
                               seen_slot_gens: &mut HashMap<String, u64>,
                               active_hubs: &mut HashSet<String>,
                               emit: &mut F| {
        name_sync.drain_failures(synced_names, synced_lan_urls);
        if matches!(state, ConnectionState::Disconnected { .. }) {
            active_hubs.remove(&hub_id);
            synced_names.remove(&hub_id);
            synced_lan_urls.remove(&hub_id);
            seen_slot_gens.remove(&hub_id);
        } else {
            active_hubs.insert(hub_id.clone());
            // 收到 Connecting 或检测到 slot_gen 变更（如删 Hub 后立即同 hub_id 重配），立即失效缓存避免跳过首同步。
            let gen_changed = slot_gen
                .filter(|&g| g != 0)
                .is_some_and(|g| seen_slot_gens.insert(hub_id.clone(), g) != Some(g));
            if matches!(state, ConnectionState::Connecting) || gen_changed {
                synced_names.remove(&hub_id);
                synced_lan_urls.remove(&hub_id);
            }
        }
        if matches!(state, ConnectionState::Connected { .. })
            && let Some(pool) = owner.upgrade()
        {
            if let Some((rev, name)) = pool.latest_hub_name(&hub_id)
                && synced_names.get(&hub_id).map(String::as_str) != Some(name.as_str())
            {
                synced_names.insert(hub_id.clone(), name.clone());
                name_sync.enqueue(hub_id.clone(), rev, name);
            }
            if let Some(urls) = pool.latest_hub_lan_urls(&hub_id)
                && synced_lan_urls.get(&hub_id) != Some(&urls)
            {
                synced_lan_urls.insert(hub_id.clone(), urls.clone());
                name_sync.enqueue_lan_urls(hub_id.clone(), urls);
            }
        }
        emit(BridgeEventDto::StateChanged {
            hub_id,
            connection: state,
        });
    };
    loop {
        let event = tokio::select! {
            biased;
            Some(failure) = name_sync.recv_failure() => {
                apply_sync_failure(failure, &mut synced_names, &mut synced_lan_urls);
                continue;
            }
            ev = input.recv() => match ev {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "桥接事件流滞后，仅对溢出 Hub 重推滞后信号与最新快照");
                    let Some(pool) = owner.upgrade() else { break };
                    // 仅清理并重推真实发生溢出的 Hub，绝不广播全局 StreamLagged 或覆盖健康 Hub 状态。
                    let overflowed = input.clear_overflowed_hubs();
                    if overflowed.is_empty() {
                        continue;
                    }
                    let snapshots: HashMap<String, ConnectionState> =
                        pool.snapshot_states().into_iter().collect();
                    let mut sorted_overflowed: Vec<String> = overflowed.into_iter().collect();
                    sorted_overflowed.sort();
                    for hub_id in sorted_overflowed {
                        match snapshots.get(&hub_id) {
                            Some(state) => {
                                let latest_seq = match state {
                                    ConnectionState::Connected { latest_seq, .. } => {
                                        Some(*latest_seq)
                                    }
                                    _ => None,
                                };
                                emit(BridgeEventDto::StreamLagged {
                                    hub_id: Some(hub_id.clone()),
                                    latest_seq,
                                });
                                let slot_gen = pool.active_slot_gen(&hub_id);
                                sync_and_emit_state(
                                    hub_id,
                                    slot_gen,
                                    state.clone(),
                                    &mut name_sync,
                                    &mut synced_names,
                                    &mut synced_lan_urls,
                                    &mut seen_slot_gens,
                                    &mut active_hubs,
                                    &mut emit,
                                );
                            }
                            None => {
                                if active_hubs.contains(&hub_id) {
                                    emit(BridgeEventDto::StreamLagged {
                                        hub_id: Some(hub_id.clone()),
                                        latest_seq: None,
                                    });
                                    sync_and_emit_state(
                                        hub_id,
                                        None,
                                        ConnectionState::Disconnected { reason: None },
                                        &mut name_sync,
                                        &mut synced_names,
                                        &mut synced_lan_urls,
                                        &mut seen_slot_gens,
                                        &mut active_hubs,
                                        &mut emit,
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
        };
        let slot_gen = event.slot_gen;
        match event.event {
            HubEvent::StateChanged { hub_id, state } => {
                let is_disconnected = matches!(state, ConnectionState::Disconnected { .. });
                if !owner
                    .upgrade()
                    .is_some_and(|pool| pool.is_event_current(&hub_id, slot_gen, is_disconnected))
                {
                    continue;
                }
                sync_and_emit_state(
                    hub_id,
                    Some(slot_gen),
                    state,
                    &mut name_sync,
                    &mut synced_names,
                    &mut synced_lan_urls,
                    &mut seen_slot_gens,
                    &mut active_hubs,
                    &mut emit,
                );
            }
            HubEvent::Envelope { hub_id, envelope } => {
                if !owner
                    .upgrade()
                    .is_some_and(|pool| pool.is_event_current(&hub_id, slot_gen, false))
                {
                    continue;
                }
                emit(input.batch(hub_id, slot_gen, envelope).await);
            }
            HubEvent::StreamLagged { hub_id, latest_seq } => {
                if !owner
                    .upgrade()
                    .is_some_and(|pool| pool.is_event_current(&hub_id, slot_gen, false))
                {
                    continue;
                }
                emit(BridgeEventDto::StreamLagged {
                    hub_id: Some(hub_id),
                    latest_seq: Some(latest_seq),
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "bridge/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "bridge/sync_tests.rs"]
mod sync_tests;
