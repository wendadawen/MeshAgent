//! 桌面端与移动端共用的桥接契约、异步无阻塞 Hub 操作门面与连接事件转发循环。

use std::collections::HashMap;
use std::sync::Arc;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, EventEnvelope, LinkInfo, Reply, ServerInfo};
use serde::Serialize;

use crate::notify::NotifyTarget;
use crate::pool::HubPool;
use crate::store::FileHubStore;
use crate::traits::{ConnectionState, ConnectionVia, HubEntry, HubEvent, HubNetworkPatch};

/// 推给前端的统一 Tauri 事件通道名（桌面端与移动端共用）。
pub const BRIDGE_EVENT_NAME: &str = "mesh://bridge-event";

/// 推给前端的连接状态快照（与 `clients/ui/src/bridge/interface.ts` 字段严格对齐）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HubConnectionStateDto {
    Disconnected {
        reason: Option<ErrorPayload>,
    },
    Connecting,
    #[serde(rename_all = "camelCase")]
    Connected {
        server: ServerInfo,
        link: Option<LinkInfo>,
        latest_seq: u64,
        latency_ms: Option<u64>,
        via: ConnectionVia,
    },
    Reconnecting {
        attempt: u32,
    },
}

impl From<ConnectionState> for HubConnectionStateDto {
    fn from(value: ConnectionState) -> Self {
        match value {
            ConnectionState::Disconnected { reason } => Self::Disconnected { reason },
            ConnectionState::Connecting => Self::Connecting,
            ConnectionState::Connected {
                server,
                link,
                latest_seq,
                latency_ms,
                via,
            } => Self::Connected {
                server,
                link,
                latest_seq,
                latency_ms,
                via,
            },
            ConnectionState::Reconnecting { attempt } => Self::Reconnecting { attempt },
        }
    }
}

/// 推给前端的统一桥接事件（桌面端与移动端共享同一线协议）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeEventDto {
    #[serde(rename_all = "camelCase")]
    StateChanged {
        hub_id: String,
        connection: HubConnectionStateDto,
    },
    #[serde(rename_all = "camelCase")]
    Envelope {
        hub_id: String,
        envelope: EventEnvelope,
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

    pub async fn hub_state(&self, hub_id: &str) -> HubConnectionStateDto {
        self.pool.state(hub_id).await.map_or(
            HubConnectionStateDto::Disconnected { reason: None },
            HubConnectionStateDto::from,
        )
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

/// 统一桥接事件转发循环：消费 `HubPool` 事件并异步无阻塞同步变更后的 Hub 名称。
pub async fn run_event_forwarder<F>(pool: Arc<HubPool>, hubs: Arc<FileHubStore>, mut emit: F)
where
    F: FnMut(BridgeEventDto) + Send,
{
    let mut rx = pool.subscribe();
    let mut synced_names: HashMap<String, String> = HashMap::new();
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "桥接事件流滞后，通知前端重载活跃会话");
                emit(BridgeEventDto::StreamLagged);
                continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        let payload = match event {
            HubEvent::StateChanged { hub_id, state } => {
                if let ConnectionState::Connected { ref server, .. } = state
                    && synced_names.get(&hub_id).map(String::as_str) != Some(server.name.as_str())
                {
                    let store = Arc::clone(&hubs);
                    let id = hub_id.clone();
                    let name = server.name.clone();
                    synced_names.insert(hub_id.clone(), server.name.clone());
                    // 落盘含原子重命名与 fsync，统一交由阻塞线程池执行，避免桌面与移动端事件转发卡顿。
                    tokio::spawn(async move {
                        let res =
                            tokio::task::spawn_blocking(move || store.sync_hub_name(&id, &name))
                                .await;
                        if let Ok(Err(err)) = res {
                            tracing::warn!("同步 Hub 名称失败: {err}");
                        }
                    });
                }
                BridgeEventDto::StateChanged {
                    hub_id,
                    connection: HubConnectionStateDto::from(state),
                }
            }
            HubEvent::Envelope { hub_id, envelope } => {
                BridgeEventDto::Envelope { hub_id, envelope }
            }
        };
        emit(payload);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::conn::ConnectionProfile;
    use crate::notify::NotifyTargetKind;
    use crate::traits::{HubConfig, NetworkMode};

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

        let connected = HubConnectionStateDto::from(ConnectionState::Connected {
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
        });
        let val = serde_json::to_value(connected)?;
        assert_eq!(val["state"], "connected");
        assert_eq!(val["latestSeq"], 42);
        assert_eq!(val["latencyMs"], 12);
        assert_eq!(val["via"], "lan");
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
}
