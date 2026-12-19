//! 桌面端与移动端共用的桥接契约、异步无阻塞 Hub 操作门面与连接事件转发循环。

mod batch;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, EventEnvelope, Reply};
use serde::Serialize;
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
    NotificationClicked {
        target: NotifyTarget,
    },
    StreamLagged,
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
    // 串行有界写盘队列，避免多次改名在阻塞池乱序覆盖；仅在落盘成功后才记录已同步名称。
    let (sync_tx, mut sync_rx) = tokio::sync::mpsc::channel::<(String, String)>(64);
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::channel::<(String, String)>(64);
    let sync_store = Arc::clone(&hubs);
    let sync_worker = tokio::spawn(async move {
        while let Some((id, name)) = sync_rx.recv().await {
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
    let sync_and_emit_state = |hub_id: String,
                               state: ConnectionState,
                               synced_names: &mut HashMap<String, String>,
                               active_hubs: &mut HashSet<String>,
                               emit: &mut F| {
        if matches!(state, ConnectionState::Disconnected { .. }) {
            active_hubs.remove(&hub_id);
            synced_names.remove(&hub_id);
        } else {
            active_hubs.insert(hub_id.clone());
        }
        if let ConnectionState::Connected { ref server, .. } = state
            && synced_names.get(&hub_id).map(String::as_str) != Some(server.name.as_str())
        {
            let _ = sync_tx.try_send((hub_id.clone(), server.name.clone()));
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
                    emit(BridgeEventDto::StreamLagged);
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
            HubEvent::StreamLagged { .. } => {
                emit(BridgeEventDto::StreamLagged);
            }
        }
    }
    drop(sync_tx);
    let _ = sync_worker.await;
}

#[cfg(test)]
mod tests {
    use mesh_protocol::ServerInfo;
    use serde_json::json;

    use crate::conn::ConnectionProfile;
    use crate::notify::NotifyTargetKind;
    use crate::traits::{ConnectionVia, HubConfig, NetworkMode};

    use super::*;

    #[test]
    fn bridge_event_and_connection_state_wire_schemas_match_frontend_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        let target = NotifyTarget {
            hub_id: "hub-1".into(),
            session_id: Some("sess-9".into()),
            kind: NotifyTargetKind::Done,
            turn_id: Some("turn-3".into()),
            request_id: None,
        };
        assert_eq!(
            serde_json::to_value(BridgeEventDto::NotificationClicked { target })?,
            json!({
                "kind": "notification_clicked",
                "target": { "hubId": "hub-1", "sessionId": "sess-9", "kind": "done", "turnId": "turn-3" }
            })
        );
        let summary = NotifyTarget::hub_summary("hub-2", NotifyTargetKind::Approval)
            .ok_or("missing summary")?;
        assert_eq!(
            serde_json::to_value(BridgeEventDto::NotificationClicked { target: summary })?,
            json!({
                "kind": "notification_clicked",
                "target": { "hubId": "hub-2", "kind": "approval" }
            })
        );

        let connected = ConnectionState::Connected {
            server: ServerInfo {
                node_id: "hub-1".into(),
                name: "Mac".into(),
                version: "0.6.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            },
            link: None,
            latest_seq: 42,
            latency_ms: Some(12),
            via: ConnectionVia::Lan,
        };
        let val = serde_json::to_value(&connected)?;
        assert_eq!(val["state"], "connected");
        assert_eq!(val["latestSeq"], 42);
        assert_eq!(val["latencyMs"], 12);
        assert_eq!(val["via"], "lan");
        assert_eq!(
            serde_json::to_value(ConnectionState::Disconnected { reason: None })?,
            json!({ "state": "disconnected", "reason": null })
        );
        assert_eq!(
            serde_json::to_value(ConnectionState::Connecting)?,
            json!({ "state": "connecting" })
        );
        assert_eq!(
            serde_json::to_value(ConnectionState::Reconnecting { attempt: 3 })?,
            json!({ "state": "reconnecting", "attempt": 3 })
        );
        Ok(())
    }

    #[tokio::test]
    async fn hub_client_runs_store_operations_and_pin_checks_async()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "mesh-connector-bridge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let store = Arc::new(FileHubStore::in_app_dir(&dir));
        store.save(&HubConfig {
            hub_id: "h1".into(),
            name: "Mac".into(),
            lan_urls: vec!["ws://127.0.0.1:1/ws".into()],
            relay_url: None,
            hub_pub_key: Some("pk-1".into()),
            token: Some("tok-1".into()),
            network_mode: NetworkMode::Auto,
        })?;
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
        let client = HubClient::new(pool, Arc::clone(&store));

        let hubs = client.list_hubs().await?;
        assert_eq!(hubs.len(), 1);
        assert_eq!(hubs[0].hub_id, "h1");
        assert!(store.has_hub("h1"));
        assert!(!store.has_hub("missing"));
        assert!(client.has_pinned_hub("h1", "pk-1").await?);
        assert!(!client.has_pinned_hub("h1", "pk-other").await?);

        let updated = client
            .update_hub_network(
                "h1",
                HubNetworkPatch {
                    network_mode: Some(NetworkMode::LanOnly),
                    relay_url: None,
                },
            )
            .await?;
        assert_eq!(updated.network_mode, NetworkMode::LanOnly);

        client.remove_hub("h1").await?;
        assert!(client.list_hubs().await?.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn run_event_forwarder_replays_snapshots_and_vanished_hubs_after_lag()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!(
            "mesh-connector-lag-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let store = Arc::new(FileHubStore::in_app_dir(&dir));
        let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
        let connected = |id: &str, name: &str| ConnectionState::Connected {
            server: ServerInfo {
                node_id: id.into(),
                name: name.into(),
                version: "0.7.5".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            },
            link: None,
            latest_seq: 9,
            latency_ms: Some(2),
            via: ConnectionVia::Lan,
        };
        pool.set_test_slot_state("hub-live", connected("hub-live", "在线主机"));
        pool.set_test_slot_state("hub-gone", connected("hub-gone", "已删主机"));

        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let forward_pool = Arc::clone(&pool);
        let forward_store = Arc::clone(&store);
        let task = tokio::spawn(async move {
            run_event_forwarder(forward_pool, forward_store, move |ev| {
                let _ = out_tx.send(ev);
            })
            .await;
        });

        // 让 forwarder 订阅就绪并消费初始 hub-gone 上线事件（记入 active_hubs）。
        tokio::task::yield_now().await;
        pool.send_test_state("hub-gone", connected("hub-gone", "已删主机"));
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), out_rx.recv())
            .await?
            .ok_or("未收到初始状态事件")?;
        assert!(matches!(
            first,
            BridgeEventDto::StateChanged { ref hub_id, .. } if hub_id == "hub-gone"
        ));

        // 同一轮同步移槽并灌满广播通道，必然让 forwarder 收到真实 RecvError::Lagged。
        pool.remove_test_slot("hub-gone");
        pool.broadcast_test_lag("hub-live");

        let mut saw_lag = false;
        let mut live_replayed = false;
        let mut gone_replayed = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(ev) = out_rx.recv().await {
                match ev {
                    BridgeEventDto::StreamLagged => saw_lag = true,
                    BridgeEventDto::StateChanged {
                        hub_id,
                        connection: ConnectionState::Connected { latest_seq: 9, .. },
                    } if saw_lag && hub_id == "hub-live" => live_replayed = true,
                    BridgeEventDto::StateChanged {
                        hub_id,
                        connection: ConnectionState::Disconnected { reason: None },
                    } if saw_lag && hub_id == "hub-gone" => gone_replayed = true,
                    _ => {}
                }
                if saw_lag && live_replayed && gone_replayed {
                    break;
                }
            }
        })
        .await?;
        assert!(saw_lag, "滞后后必须发出 StreamLagged");
        assert!(live_replayed, "StreamLagged 后必须重推在线 Hub 的最新快照");
        assert!(
            gone_replayed,
            "StreamLagged 后必须为已消失 Hub 补发 Disconnected"
        );

        pool.remove_test_slot("hub-live");
        drop(pool);
        tokio::time::timeout(Duration::from_secs(2), task).await??;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
