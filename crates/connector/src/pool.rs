//! 多 Hub 连接池。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{Command, PairingPayload, Reply};
use mesh_transport::{
    MeshTransport, Transport, decode_public_key, lan_url, sanitize_relay_url_for_pairing,
    validate_relay_url,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::conn::pair::redeem_pairing_once;
use crate::conn::{ConnArgs, ConnTiming, ConnectionProfile, PendingRpc, spawn_conn};
use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubConnector, HubEvent};

/// 广播事件通道容量（大于服务端单批 2000 补齐上限，避免移动后台 WebView 挂起致 Lagged 丢帧）。
const EVENTS_BROADCAST_CAP: usize = 4096;

struct HubSlot {
    config: HubConfig,
    cancel_tx: watch::Sender<bool>,
    wake: Arc<Notify>,
    state_rx: watch::Receiver<ConnectionState>,
    rpc_tx: mpsc::Sender<PendingRpc>,
    join: StdMutex<Option<JoinHandle<()>>>,
}

/// Link 原生端共享的多 Hub 连接池。
pub struct HubPool {
    transport: Arc<dyn Transport>,
    events_tx: broadcast::Sender<HubEvent>,
    hubs: StdMutex<HashMap<String, HubSlot>>,
    /// 跨重连/重建保留的 `hub_id -> (last_seq, synced)` 续传游标，仅在显式 disconnect 时清除。
    cursors: Arc<StdMutex<HashMap<String, (u64, bool)>>>,
    /// 每个槽位当前生效的连接代际号，抑制并发重连时旧连接迟到的 `Disconnected` 事件。
    active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    next_gen: AtomicU64,
    slot_lock: AsyncMutex<()>,
    timing: ConnTiming,
}

impl HubPool {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self::with_profile(transport, ConnectionProfile::Desktop)
    }

    /// 按客户端运行形态创建使用默认 `MeshTransport` 的连接池（屏蔽桌面/移动壳对 `mesh-transport` 的直接依赖）。
    pub fn default_client(profile: ConnectionProfile) -> Self {
        Self::with_profile(Arc::new(MeshTransport::client()), profile)
    }

    /// 按客户端运行形态（桌面端/移动端）构造连接池。
    pub fn with_profile(transport: Arc<dyn Transport>, profile: ConnectionProfile) -> Self {
        Self::with_timing(transport, ConnTiming::for_profile(profile))
    }

    pub(crate) fn with_timing(transport: Arc<dyn Transport>, timing: ConnTiming) -> Self {
        let (events_tx, _) = broadcast::channel(EVENTS_BROADCAST_CAP);
        Self {
            transport,
            events_tx,
            hubs: StdMutex::new(HashMap::new()),
            cursors: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::new())),
            next_gen: AtomicU64::new(1),
            slot_lock: AsyncMutex::new(()),
            timing,
        }
    }

    /// 用配对码换取凭证：以未配对身份临时连上 Hub 兑换后立即断开，返回带凭证、可直接连接的配置。
    pub async fn pair(&self, code: &str, link_name: &str) -> Result<HubConfig, ConnectorError> {
        let payload = PairingPayload::decode(code)
            .map_err(|err| ConnectorError::InvalidPairingCode(err.to_string()))?;
        if matches!(
            self.state(&payload.node_id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            return Err(ConnectorError::Transport(
                "已连接该 Hub，无需重复配对".into(),
            ));
        }
        let pub_key = payload.hub_pub_key.trim().to_owned();
        decode_public_key(&pub_key).map_err(|err| {
            ConnectorError::InvalidPairingCode(format!("配对码中的 Hub 公钥无效: {err}"))
        })?;
        let sanitized_relay = match payload
            .relay_url
            .as_deref()
            .map(sanitize_relay_url_for_pairing)
            .filter(|s| !s.is_empty())
        {
            Some(url) => Some(validate_relay_url(&url).map_err(|err| {
                ConnectorError::InvalidPairingCode(format!("配对码中的中继地址无效: {err}"))
            })?),
            None => None,
        };
        let mut hub = HubConfig {
            hub_id: payload.node_id,
            name: payload.name,
            lan_urls: payload.lan_addrs.iter().map(|addr| lan_url(addr)).collect(),
            relay_url: sanitized_relay,
            hub_pub_key: Some(pub_key),
            token: None,
            lan_first: true,
            use_relay: true,
        };
        let token = redeem_pairing_once(
            Arc::clone(&self.transport),
            &hub,
            code,
            link_name,
            self.timing.handshake_timeout,
        )
        .await
        .map_err(|err| match err {
            ConnectorError::Disconnected(_) | ConnectorError::Timeout(_) => {
                let mut targets = hub.lan_urls.clone();
                if let Some(r) = &hub.relay_url {
                    targets.push(r.clone());
                }
                ConnectorError::Transport(format!("无法连接 {}", targets.join("、")))
            }
            other => other,
        })?;
        hub.token = Some(token);
        Ok(hub)
    }

    async fn connect_slot(&self, slot_id: String, config: HubConfig) {
        let _guard = self.slot_lock.lock().await;
        // 若同配置槽位已在运行（如移动端切回前台触发重连/探活），只发唤醒信号保留原 ConnMachine 与 last_seq，绝不销毁重建！
        {
            let hubs = lock(&self.hubs);
            if let Some(existing) = hubs.get(&slot_id)
                && existing.config == config
                && !matches!(
                    *existing.state_rx.borrow(),
                    ConnectionState::Disconnected { .. }
                )
            {
                existing.wake.notify_one();
                return;
            }
        }
        let conn_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        lock(&self.active_gens).insert(slot_id.clone(), conn_gen);
        self.stop_hub_locked(&slot_id, false).await;
        let (initial_seq, initial_synced) = lock(&self.cursors)
            .get(&slot_id)
            .copied()
            .unwrap_or((0, false));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (state_tx, state_rx) = watch::channel(ConnectionState::Connecting);
        let (rpc_tx, rpc_rx) = mpsc::channel(64);
        let wake = Arc::new(Notify::new());
        let args = ConnArgs {
            slot_id: slot_id.clone(),
            config: config.clone(),
            transport: Arc::clone(&self.transport),
            events_tx: self.events_tx.clone(),
            cursors: Arc::clone(&self.cursors),
            active_gens: Arc::clone(&self.active_gens),
            conn_gen,
            wake: Arc::clone(&wake),
            initial_seq,
            initial_synced,
            timing: self.timing,
        };
        let join = spawn_conn(args, state_tx, rpc_rx, cancel_rx);
        lock(&self.hubs).insert(
            slot_id,
            HubSlot {
                config,
                cancel_tx,
                wake,
                state_rx,
                rpc_tx,
                join: StdMutex::new(Some(join)),
            },
        );
    }

    async fn stop_hub(&self, hub_id: &str) -> bool {
        let _guard = self.slot_lock.lock().await;
        self.stop_hub_locked(hub_id, true).await
    }

    async fn stop_hub_locked(&self, hub_id: &str, clear_cursor: bool) -> bool {
        if clear_cursor {
            lock(&self.cursors).remove(hub_id);
            lock(&self.active_gens).remove(hub_id);
        }
        let slot = {
            let mut hubs = lock(&self.hubs);
            hubs.remove(hub_id)
        };
        let Some(slot) = slot else {
            return false;
        };
        let _ = slot.cancel_tx.send(true);
        slot.wake.notify_one();
        let handle = lock(&slot.join).take();
        drop(slot);
        let Some(mut handle) = handle else {
            return true;
        };
        if tokio::time::timeout(Duration::from_secs(2), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
        true
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

async fn wait_ready(
    state_rx: &mut watch::Receiver<ConnectionState>,
    hub_id: &str,
    limit: Duration,
) -> Result<(), ConnectorError> {
    if let Some(result) = ready_result(&state_rx.borrow(), hub_id) {
        return result;
    }
    let wait = state_rx.wait_for(|state| {
        matches!(
            state,
            ConnectionState::Connected { .. } | ConnectionState::Disconnected { .. }
        )
    });
    let reached = tokio::time::timeout(limit, wait).await;
    match reached {
        Ok(Ok(state)) => ready_result(&state, hub_id)
            .unwrap_or_else(|| Err(ConnectorError::Disconnected(hub_id.to_owned()))),
        _ => Err(ConnectorError::Disconnected(hub_id.to_owned())),
    }
}

fn ready_result(state: &ConnectionState, hub_id: &str) -> Option<Result<(), ConnectorError>> {
    match state {
        ConnectionState::Connected { .. } => Some(Ok(())),
        ConnectionState::Disconnected {
            reason: Some(reason),
        } => Some(Err(ConnectorError::Remote(reason.clone()))),
        ConnectionState::Disconnected { reason: None } => {
            Some(Err(ConnectorError::Disconnected(hub_id.to_owned())))
        }
        _ => None,
    }
}

#[async_trait]
impl HubConnector for HubPool {
    async fn connect(&self, config: HubConfig) -> Result<(), ConnectorError> {
        let slot_id = config.hub_id.clone();
        self.connect_slot(slot_id, config).await;
        Ok(())
    }

    async fn disconnect(&self, hub_id: &str) -> Result<(), ConnectorError> {
        if self.stop_hub(hub_id).await {
            Ok(())
        } else {
            Err(ConnectorError::HubNotFound(hub_id.to_owned()))
        }
    }

    async fn state(&self, hub_id: &str) -> Option<ConnectionState> {
        lock(&self.hubs)
            .get(hub_id)
            .map(|slot| slot.state_rx.borrow().clone())
    }

    async fn send_command(&self, hub_id: &str, command: Command) -> Result<Reply, ConnectorError> {
        let (rpc_tx, mut state_rx) = {
            let hubs = lock(&self.hubs);
            let slot = hubs
                .get(hub_id)
                .ok_or_else(|| ConnectorError::HubNotFound(hub_id.to_owned()))?;
            (slot.rpc_tx.clone(), slot.state_rx.clone())
        };
        wait_ready(&mut state_rx, hub_id, self.timing.connect_wait).await?;
        let (reply_tx, reply_rx) = oneshot::channel();
        rpc_tx
            .send(PendingRpc { command, reply_tx })
            .await
            .map_err(|_| ConnectorError::Disconnected(hub_id.to_owned()))?;
        match tokio::time::timeout(self.timing.request_timeout, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectorError::Disconnected(hub_id.to_owned())),
            Err(_) => Err(ConnectorError::Timeout(hub_id.to_owned())),
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events_tx.subscribe()
    }
}

#[cfg(test)]
mod tests;
