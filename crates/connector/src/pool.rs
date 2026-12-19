//! 多 Hub 连接池。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};
use std::time::Duration;

use mesh_protocol::{Command, Reply};
use mesh_transport::{Dialer, MeshDialer, PairingPayload, decode_public_key, lan_url};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::conn::pair::redeem_pairing_once;
use crate::conn::{ConnArgs, ConnTiming, ConnectionProfile, PendingRpc, spawn_conn};
use crate::store::normalize_relay_url;
use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubEntry, HubEvent};

/// 广播事件通道容量（缓冲重连补齐与瞬时突发流量，降低订阅方触发 `Lagged` 的概率）。
const EVENTS_BROADCAST_CAP: usize = 4096;

struct HubSlot {
    config: HubConfig,
    cancel_tx: watch::Sender<bool>,
    wake_tx: watch::Sender<u64>,
    state_rx: watch::Receiver<(ConnectionState, u64)>,
    rpc_tx: mpsc::Sender<PendingRpc>,
    join: JoinHandle<()>,
}

/// Link 原生端共享的多 Hub 连接池。
pub struct HubPool {
    dialer: Arc<dyn Dialer>,
    events_tx: broadcast::Sender<HubEvent>,
    pub(crate) frames: Arc<crate::frames::FrameSlots>,
    hubs: StdMutex<HashMap<String, HubSlot>>,
    /// 跨重连/重建保留的 `hub_id -> (last_seq, synced)` 续传游标，仅在显式 disconnect 时清除。
    cursors: Arc<StdMutex<HashMap<String, (u64, bool)>>>,
    /// 每个槽位当前生效的连接代际号，抑制并发重连时旧连接迟到的 `Disconnected` 事件。
    active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    next_gen: AtomicU64,
    slot_locks: StdMutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    timing: ConnTiming,
}

impl HubPool {
    pub fn new(dialer: Arc<dyn Dialer>) -> Self {
        Self::with_timing(dialer, ConnTiming::default())
    }

    /// 按客户端运行形态创建使用默认 `MeshDialer` 的连接池（屏蔽桌面/移动壳对 `mesh-transport` 的直接依赖）。
    pub fn default_client(profile: ConnectionProfile) -> Self {
        Self::with_timing(Arc::new(MeshDialer), ConnTiming::for_profile(profile))
    }

    pub(crate) fn with_timing(dialer: Arc<dyn Dialer>, timing: ConnTiming) -> Self {
        let (events_tx, _) = broadcast::channel(EVENTS_BROADCAST_CAP);
        Self {
            dialer,
            events_tx,
            frames: Arc::default(),
            hubs: StdMutex::new(HashMap::new()),
            cursors: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::new())),
            next_gen: AtomicU64::new(1),
            slot_locks: StdMutex::new(HashMap::new()),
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
        let sanitized_relay = match payload.relay_url.as_deref() {
            Some(raw) => normalize_relay_url(raw).map_err(|err| {
                ConnectorError::InvalidPairingCode(format!("配对码中的中继地址无效: {err}"))
            })?,
            None => None,
        };
        let mut hub = HubConfig {
            hub_id: payload.node_id,
            name: payload.name,
            lan_urls: payload.lan_addrs.iter().map(|addr| lan_url(addr)).collect(),
            relay_url: sanitized_relay,
            hub_pub_key: Some(pub_key),
            token: None,
            network_mode: Default::default(),
        };
        let token = redeem_pairing_once(
            Arc::clone(&self.dialer),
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

    /// 桥接层从读取配置开始持锁，直到槽位变更完成。各 Hub 独立排队，空闲锁不常驻。
    pub(crate) async fn lock_hub(&self, hub_id: &str) -> OwnedMutexGuard<()> {
        let mutex = {
            let mut locks = lock(&self.slot_locks);
            locks.retain(|_, weak| weak.strong_count() > 0);
            let entry = locks.entry(hub_id.to_owned()).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let mutex = Arc::new(AsyncMutex::new(()));
                *entry = Arc::downgrade(&mutex);
                mutex
            })
        };
        mutex.lock_owned().await
    }

    /// 注册并启动对某个 Hub 的持久连接（含自动心跳与秒级重连）。
    pub async fn connect(&self, config: HubConfig) -> Result<(), ConnectorError> {
        let _guard = self.lock_hub(&config.hub_id).await;
        self.connect_locked(config).await;
        Ok(())
    }

    /// 只替换已启动且目标改变的连接，不因偏好写入自动连接离线 Hub。
    pub(crate) async fn update_network_locked(&self, entry: &HubEntry) {
        let config = {
            let hubs = lock(&self.hubs);
            let Some(slot) = hubs.get(&entry.hub_id) else {
                return;
            };
            let next = HubConfig {
                network_mode: entry.network_mode,
                relay_url: entry.relay_url.clone(),
                ..slot.config.clone()
            };
            if slot.config.same_connection_target(&next)
                || matches!(
                    slot.state_rx.borrow().0,
                    ConnectionState::Disconnected { .. }
                )
            {
                return;
            }
            next
        };
        self.connect_locked(config).await;
    }

    pub(crate) async fn connect_locked(&self, config: HubConfig) {
        let hub_id = config.hub_id.clone();
        // 若同配置槽位已在运行（如移动端切回前台触发重连/探活），只发唤醒信号保留原 ConnMachine 与 last_seq，绝不销毁重建！
        {
            let hubs = lock(&self.hubs);
            if let Some(existing) = hubs.get(&hub_id)
                && existing.config.same_connection_target(&config)
                && !matches!(
                    existing.state_rx.borrow().0,
                    ConnectionState::Disconnected { .. }
                )
            {
                existing
                    .wake_tx
                    .send_modify(|seq| *seq = seq.wrapping_add(1));
                return;
            }
        }
        let conn_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        lock(&self.active_gens).insert(hub_id.clone(), conn_gen);
        self.stop_hub_locked(&hub_id, false).await;
        let (initial_seq, initial_synced) = lock(&self.cursors)
            .get(&hub_id)
            .copied()
            .unwrap_or((0, false));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (wake_tx, wake_rx) = watch::channel(0u64);
        let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
        let (rpc_tx, rpc_rx) = mpsc::channel(64);
        let args = ConnArgs {
            config: config.clone(),
            dialer: Arc::clone(&self.dialer),
            events_tx: self.events_tx.clone(),
            frames: Arc::clone(&self.frames),
            cursors: Arc::clone(&self.cursors),
            active_gens: Arc::clone(&self.active_gens),
            conn_gen,
            initial_seq,
            initial_synced,
            timing: self.timing,
        };
        let join = spawn_conn(args, state_tx, rpc_rx, cancel_rx, wake_rx);
        lock(&self.hubs).insert(
            hub_id,
            HubSlot {
                config,
                cancel_tx,
                wake_tx,
                state_rx,
                rpc_tx,
                join,
            },
        );
    }

    /// 断开并移除指定 Hub。
    pub async fn disconnect(&self, hub_id: &str) -> Result<(), ConnectorError> {
        let _guard = self.lock_hub(hub_id).await;
        if self.stop_hub_locked(hub_id, true).await {
            Ok(())
        } else {
            Err(ConnectorError::HubNotFound(hub_id.to_owned()))
        }
    }

    /// 唤醒所有运行中（非 `Disconnected`）的 Hub 槽位立即探活或跳过退避重连，供移动端原生切网监听直连调用。
    pub fn wake_active(&self) {
        let hubs = lock(&self.hubs);
        for slot in hubs.values() {
            if !matches!(
                slot.state_rx.borrow().0,
                ConnectionState::Disconnected { .. }
            ) {
                slot.wake_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
            }
        }
    }

    /// 获取指定 Hub 当前连接状态。
    pub async fn state(&self, hub_id: &str) -> Option<ConnectionState> {
        lock(&self.hubs)
            .get(hub_id)
            .map(|slot| slot.state_rx.borrow().0.clone())
    }

    /// 原子快照当前连接池中全部 Hub 的最新连接状态，供订阅端在广播 `Lagged` 后对账。
    pub fn snapshot_states(&self) -> Vec<(String, ConnectionState)> {
        lock(&self.hubs)
            .iter()
            .map(|(hub_id, slot)| (hub_id.clone(), slot.state_rx.borrow().0.clone()))
            .collect()
    }

    /// 向指定 Hub 发送强类型 RPC 指令并等待带超时的响应。
    pub async fn send_command(
        &self,
        hub_id: &str,
        command: Command,
    ) -> Result<Reply, ConnectorError> {
        let (rpc_tx, mut state_rx) = {
            let hubs = lock(&self.hubs);
            let slot = hubs
                .get(hub_id)
                .ok_or_else(|| ConnectorError::HubNotFound(hub_id.to_owned()))?;
            (slot.rpc_tx.clone(), slot.state_rx.clone())
        };
        let epoch = wait_ready(&mut state_rx, hub_id, self.timing.connect_wait).await?;
        let deadline = tokio::time::Instant::now() + self.timing.request_timeout;
        let (reply_tx, reply_rx) = oneshot::channel();
        tokio::time::timeout_at(
            deadline,
            rpc_tx.send(PendingRpc {
                session_epoch: epoch,
                command,
                deadline,
                reply_tx,
            }),
        )
        .await
        .map_err(|_| ConnectorError::Timeout(hub_id.to_owned()))?
        .map_err(|_| ConnectorError::Disconnected(hub_id.to_owned()))?;
        match tokio::time::timeout_at(deadline, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConnectorError::Disconnected(hub_id.to_owned())),
            Err(_) => Err(ConnectorError::Timeout(hub_id.to_owned())),
        }
    }

    /// 订阅全部 Hub 的可靠事件和连接状态；高频网页画面仅由桥接转发器消费。
    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events_tx.subscribe()
    }

    pub(crate) async fn stop_hub_locked(&self, hub_id: &str, clear_cursor: bool) -> bool {
        if clear_cursor {
            lock(&self.active_gens).remove(hub_id);
        }
        let slot = lock(&self.hubs).remove(hub_id);
        let existed = slot.is_some();
        if let Some(mut slot) = slot {
            let _ = slot.cancel_tx.send(true);
            if tokio::time::timeout(Duration::from_secs(2), &mut slot.join)
                .await
                .is_err()
            {
                slot.join.abort();
                let _ = slot.join.await;
            }
        }
        self.frames.disconnect(hub_id);
        // 旧任务不再写游标后才清除；新槽位必须等本 Hub 生命周期锁释放后才能注册。
        if clear_cursor {
            lock(&self.cursors).remove(hub_id);
            if existed {
                let _ = self.events_tx.send(HubEvent::StateChanged {
                    hub_id: hub_id.to_owned(),
                    state: ConnectionState::Disconnected { reason: None },
                });
            }
        }
        existed
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 仅初次连接可以等待。状态与连接编号来自同一次快照，断线后不得换用新连接发送。
async fn wait_ready(
    state_rx: &mut watch::Receiver<(ConnectionState, u64)>,
    hub_id: &str,
    limit: Duration,
) -> Result<u64, ConnectorError> {
    let wait = state_rx.wait_for(|(state, _)| !matches!(state, ConnectionState::Connecting));
    if let Ok(Ok(snapshot)) = tokio::time::timeout(limit, wait).await {
        match &snapshot.0 {
            ConnectionState::Connected { .. } => return Ok(snapshot.1),
            ConnectionState::Disconnected { reason: Some(err) } => {
                return Err(ConnectorError::Remote(err.clone()));
            }
            _ => {}
        }
    }
    Err(ConnectorError::Disconnected(hub_id.to_owned()))
}

#[cfg(test)]
impl HubPool {
    pub(crate) fn set_test_slot_state(&self, hub_id: &str, state: ConnectionState) {
        let mut hubs = lock(&self.hubs);
        let (cancel_tx, _) = watch::channel(false);
        let (wake_tx, _) = watch::channel(0u64);
        let (_state_tx, state_rx) = watch::channel((state, 1));
        let (rpc_tx, _rpc_rx) = mpsc::channel(1);
        let join = tokio::spawn(std::future::pending::<()>());
        if let Some(old) = hubs.insert(
            hub_id.to_owned(),
            HubSlot {
                config: HubConfig {
                    hub_id: hub_id.to_owned(),
                    name: hub_id.to_owned(),
                    lan_urls: Vec::new(),
                    relay_url: None,
                    hub_pub_key: None,
                    token: None,
                    network_mode: Default::default(),
                },
                cancel_tx,
                wake_tx,
                state_rx,
                rpc_tx,
                join,
            },
        ) {
            old.join.abort();
        }
    }

    pub(crate) fn remove_test_slot(&self, hub_id: &str) {
        if let Some(slot) = lock(&self.hubs).remove(hub_id) {
            slot.join.abort();
        }
    }

    pub(crate) fn send_test_state(&self, hub_id: &str, state: ConnectionState) {
        let _ = self.events_tx.send(HubEvent::StateChanged {
            hub_id: hub_id.to_owned(),
            state,
        });
    }

    pub(crate) fn send_test_envelope(
        &self,
        hub_id: &str,
        seq: u64,
        session_id: Option<&str>,
        event: mesh_protocol::Event,
    ) {
        let _ = self.events_tx.send(HubEvent::Envelope {
            hub_id: hub_id.to_owned(),
            envelope: mesh_protocol::EventEnvelope {
                seq,
                ts: 0,
                session_id: session_id.map(str::to_owned),
                event,
            },
        });
    }

    pub(crate) fn set_test_slot_with_rpc(
        &self,
        hub_id: &str,
        state: ConnectionState,
    ) -> mpsc::Receiver<PendingRpc> {
        let mut hubs = lock(&self.hubs);
        let (cancel_tx, _) = watch::channel(false);
        let (wake_tx, _) = watch::channel(0u64);
        let (_state_tx, state_rx) = watch::channel((state, 1));
        let (rpc_tx, rpc_rx) = mpsc::channel(8);
        let join = tokio::spawn(std::future::pending::<()>());
        if let Some(old) = hubs.insert(
            hub_id.to_owned(),
            HubSlot {
                config: HubConfig {
                    hub_id: hub_id.to_owned(),
                    name: hub_id.to_owned(),
                    lan_urls: Vec::new(),
                    relay_url: None,
                    hub_pub_key: None,
                    token: None,
                    network_mode: Default::default(),
                },
                cancel_tx,
                wake_tx,
                state_rx,
                rpc_tx,
                join,
            },
        ) {
            old.join.abort();
        }
        rpc_rx
    }

    pub(crate) fn send_test_stream_lagged(&self, hub_id: &str, latest_seq: u64) {
        let _ = self.events_tx.send(HubEvent::StreamLagged {
            hub_id: hub_id.to_owned(),
            latest_seq,
        });
    }

    pub(crate) fn broadcast_test_lag(&self, hub_id: &str) {
        for idx in 0..(EVENTS_BROADCAST_CAP + 16) {
            let _ = self.events_tx.send(HubEvent::Envelope {
                hub_id: hub_id.to_owned(),
                envelope: mesh_protocol::EventEnvelope {
                    seq: 0,
                    ts: idx as i64,
                    session_id: None,
                    event: mesh_protocol::Event::BgTasksChanged,
                },
            });
        }
    }
}

#[cfg(test)]
mod tests;
