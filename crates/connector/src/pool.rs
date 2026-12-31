//! 多 Hub 连接池。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};
use std::time::Duration;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use mesh_transport::{Dialer, MeshDialer, PairingPayload, lan_url};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::conn::pair::redeem_pairing_once;
use crate::conn::{ConnArgs, ConnTiming, ConnectionProfile, PendingRpc, spawn_conn};
use crate::store::normalize_relay_url;
use crate::traits::{ConnectionState, ConnectorError, HubConfig, HubEntry, HubEvent};

#[path = "pool/event_bus.rs"]
mod event_bus;
#[path = "pool/local_pair.rs"]
mod local_pair;

pub(crate) use self::event_bus::{
    EVENTS_BROADCAST_CAP, EventBus, StampedHubEvent, StampedReceiver,
};
pub(crate) use self::local_pair::LocalPairGuard;

#[cfg(test)]
type TestStateTx = Arc<watch::Sender<(ConnectionState, u64)>>;

struct HubSlot {
    config: HubConfig,
    cancel_tx: watch::Sender<bool>,
    wake_tx: watch::Sender<u64>,
    state_rx: watch::Receiver<(ConnectionState, u64)>,
    rpc_tx: mpsc::Sender<PendingRpc>,
    join: Option<JoinHandle<()>>,
}

/// Link 原生端共享的多 Hub 连接池。
pub struct HubPool {
    dialer: Arc<dyn Dialer>,
    events_tx: EventBus,
    hubs: StdMutex<HashMap<String, HubSlot>>,
    /// 跨重连/重建保留的 `hub_id -> (last_seq, synced)` 续传游标，仅在显式 disconnect 时清除。
    cursors: Arc<StdMutex<HashMap<String, (u64, bool)>>>,
    /// 每个槽位当前生效的连接代际号，抑制并发重连时旧连接迟到的 `Disconnected` 事件。
    active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    /// 各 Hub 在底层连接上观测到的最新名称与单调修订号，统一裁决事件转发与 RPC 改名顺序。
    hub_names: Arc<StdMutex<HashMap<String, (u64, String)>>>,
    /// 各 Hub 动态同步或发现得到的最新局域网地址列表，供桥接层异步落盘与 `connect_locked` 对齐。
    hub_lan_urls: Arc<StdMutex<HashMap<String, Vec<String>>>>,
    next_gen: AtomicU64,
    /// 跨 `network_mode` 热切换保持严格单调递增的底层连接代际计数器。
    next_live_conn_gen: Arc<AtomicU64>,
    slot_locks: StdMutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    /// 同 Hub 正在进行中的本机一键配对集合（防重入并发签发重复 Link）。
    local_pairing: Arc<StdMutex<HashSet<String>>>,
    #[cfg(test)]
    test_state_txs: StdMutex<HashMap<String, TestStateTx>>,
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
        Self {
            dialer,
            events_tx: EventBus::new(EVENTS_BROADCAST_CAP),
            hubs: StdMutex::new(HashMap::new()),
            cursors: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::new())),
            hub_names: Arc::new(StdMutex::new(HashMap::new())),
            hub_lan_urls: Arc::new(StdMutex::new(HashMap::new())),
            next_gen: AtomicU64::new(1),
            next_live_conn_gen: Arc::new(AtomicU64::new(1)),
            slot_locks: StdMutex::new(HashMap::new()),
            local_pairing: Arc::new(StdMutex::new(HashSet::new())),
            #[cfg(test)]
            test_state_txs: StdMutex::new(HashMap::new()),
            timing,
        }
    }

    /// 用配对码换取凭证：以未配对身份临时连上 Hub 兑换后立即断开，返回带凭证、可直接连接的配置。
    pub async fn pair(&self, code: &str, link_name: &str) -> Result<HubConfig, ConnectorError> {
        let payload = PairingPayload::decode(code)
            .map_err(|err| ConnectorError::InvalidPairingCode(err.to_string()))?;
        let node_id = payload.node_id.trim().to_owned();
        if node_id.is_empty() {
            return Err(ConnectorError::InvalidPairingCode(
                "配对码缺少 Hub ID".into(),
            ));
        }
        if payload.secret.trim().is_empty() {
            return Err(ConnectorError::InvalidPairingCode(
                "配对码缺少一次性配对密钥".into(),
            ));
        }
        if matches!(
            self.state(&node_id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            return Err(ConnectorError::Remote(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "已连接该 Hub，无需重复配对",
            )));
        }
        let pub_key = payload.hub_pub_key.trim().to_owned();
        let sanitized_relay = match payload.relay_url.as_deref() {
            Some(raw) if raw.trim().is_empty() => {
                return Err(ConnectorError::InvalidPairingCode(
                    "配对码中的中继地址不能为空".into(),
                ));
            }
            Some(raw) => normalize_relay_url(raw).map_err(|err| {
                ConnectorError::InvalidPairingCode(format!("配对码中的中继地址无效: {err}"))
            })?,
            None => None,
        };
        let mut hub = HubConfig {
            hub_id: node_id,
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
            ConnectorError::Timeout(_) => {
                let mut targets = hub.lan_urls.clone();
                if let Some(r) = &hub.relay_url {
                    targets.push(r.clone());
                }
                ConnectorError::Timeout(format!("无法连接 {}", targets.join("、")))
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

    #[cfg(test)]
    pub(crate) fn is_hub_locked_for_test(&self, hub_id: &str) -> bool {
        lock(&self.slot_locks)
            .get(hub_id)
            .and_then(Weak::upgrade)
            .is_some_and(|m| m.try_lock_owned().is_err())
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
                    &slot.state_rx.borrow().0,
                    ConnectionState::Disconnected { reason }
                        if !matches!(
                            reason,
                            Some(err)
                                if matches!(err.code, ErrorCode::InvalidInput | ErrorCode::HubKeyMismatch)
                        )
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
        // 若同配置槽位已在运行（含仅同步了动态 lan_urls 的情形），只发唤醒保留原 ConnMachine 与 last_seq。
        {
            let synced_lan = lock(&self.hub_lan_urls).get(&hub_id).cloned();
            let hubs = lock(&self.hubs);
            if let Some(existing) = hubs.get(&hub_id)
                && !matches!(
                    existing.state_rx.borrow().0,
                    ConnectionState::Disconnected { .. }
                )
                && (existing.config.same_connection_target(&config)
                    || synced_lan.is_some_and(|lan| {
                        HubConfig {
                            lan_urls: lan,
                            ..existing.config.clone()
                        }
                        .same_connection_target(&config)
                    }))
            {
                existing
                    .wake_tx
                    .send_modify(|seq| *seq = seq.wrapping_add(1));
                return;
            }
        }
        let conn_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let prev_gen = lock(&self.active_gens).insert(hub_id.clone(), conn_gen);
        let had_existing = prev_gen.is_some() || lock(&self.hubs).contains_key(&hub_id);
        let mut connect_guard = ConnectGuard {
            pool: self,
            hub_id: &hub_id,
            conn_gen,
            had_existing,
            committed: false,
        };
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
            cursors: Arc::clone(&self.cursors),
            active_gens: Arc::clone(&self.active_gens),
            hub_names: Arc::clone(&self.hub_names),
            hub_lan_urls: Arc::clone(&self.hub_lan_urls),
            conn_gen,
            live_conn_gen: Arc::clone(&self.next_live_conn_gen),
            initial_seq,
            initial_synced,
            timing: self.timing,
        };
        let join = spawn_conn(args, state_tx, rpc_rx, cancel_rx, wake_rx);
        lock(&self.hubs).insert(
            hub_id.clone(),
            HubSlot {
                config,
                cancel_tx,
                wake_tx,
                state_rx,
                rpc_tx,
                join: Some(join),
            },
        );
        connect_guard.committed = true;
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
        for slot in lock(&self.hubs).values() {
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

    /// 判断指定 Hub 当前是否仍在连接池中存活（用于通知投递前过滤已移除/断开 Hub 的滞留事件）。
    pub(crate) fn has_slot(&self, hub_id: &str) -> bool {
        lock(&self.hubs).contains_key(hub_id)
    }

    /// 读取指定 Hub 当前存活槽位的代际号。
    pub(crate) fn active_slot_gen(&self, hub_id: &str) -> Option<u64> {
        lock(&self.active_gens).get(hub_id).copied()
    }

    /// 校验事件携带的 `slot_gen` 是否归属当前存活槽位：
    /// - `Disconnected` 仅在槽位已彻底移除或代际匹配时放行；
    /// - 其余事件必须严格匹配当前存活槽位代际，防止删除后同 `hub_id` 重配被积压旧帧污染。
    pub(crate) fn is_event_current(
        &self,
        hub_id: &str,
        slot_gen: u64,
        is_disconnected: bool,
    ) -> bool {
        let active = self.active_slot_gen(hub_id);
        if is_disconnected {
            active.is_none() || active == Some(slot_gen)
        } else {
            slot_gen != 0 && active == Some(slot_gen)
        }
    }

    /// 读取底层连接最近一次按线序观测到的 Hub 名称及其单调修订号。
    pub(crate) fn latest_hub_name(&self, hub_id: &str) -> Option<(u64, String)> {
        lock(&self.hub_names).get(hub_id).cloned()
    }

    /// 读取底层连接最近一次动态同步或局域网发现得到的非回环局域网地址列表。
    pub(crate) fn latest_hub_lan_urls(&self, hub_id: &str) -> Option<Vec<String>> {
        lock(&self.hub_lan_urls).get(hub_id).cloned()
    }

    /// 原子快照当前连接池中全部 Hub 的最新连接状态，供订阅端在广播 `Lagged` 后对账。
    pub(crate) fn snapshot_states(&self) -> Vec<(String, ConnectionState)> {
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
        if !epoch_is_live(&state_rx, epoch) {
            return Err(ConnectorError::Disconnected(hub_id.to_owned()));
        }
        let deadline = tokio::time::Instant::now() + self.timing.request_timeout;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let pending = PendingRpc {
            session_epoch: epoch,
            command,
            deadline,
            reply_tx,
        };
        let mut send_state_rx = state_rx.clone();
        let send_res = tokio::select! {
            biased;
            res = tokio::time::timeout_at(deadline, rpc_tx.send(pending)) => res,
            _ = wait_epoch_ended(&mut send_state_rx, epoch) => {
                return Err(ConnectorError::Disconnected(hub_id.to_owned()));
            }
        };
        send_res
            .map_err(|_| ConnectorError::Timeout(hub_id.to_owned()))?
            .map_err(|_| ConnectorError::Disconnected(hub_id.to_owned()))?;
        tokio::select! {
            biased;
            res = tokio::time::timeout_at(deadline, &mut reply_rx) => match res {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(ConnectorError::Disconnected(hub_id.to_owned())),
                Err(_) => Err(ConnectorError::Timeout(hub_id.to_owned())),
            },
            _ = wait_epoch_ended(&mut state_rx, epoch) => {
                // 断线与响应可能同轮就绪，优先兑现已抵达的响应。
                match reply_rx.try_recv() {
                    Ok(result) => result,
                    Err(_) => Err(ConnectorError::Disconnected(hub_id.to_owned())),
                }
            }
        }
    }

    /// 订阅全部 Hub 的可靠事件和连接状态。
    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events_tx.subscribe_public()
    }

    /// 供连接层内部消费者（桥接转发、通知引擎）订阅携带槽位代际的事件流。
    pub(crate) fn subscribe_stamped(&self) -> StampedReceiver {
        self.events_tx.subscribe_stamped()
    }

    pub(crate) async fn stop_hub_locked(&self, hub_id: &str, clear_cursor: bool) -> bool {
        let old_gen = clear_cursor
            .then(|| lock(&self.active_gens).remove(hub_id))
            .flatten();
        // 热切换（clear_cursor=false）时保留 self.hubs 占位直至新槽位覆盖，避免期间并发 RPC 错报 HubNotFound。
        let (slot_join, existed) = {
            let mut hubs = lock(&self.hubs);
            let mut slot = if clear_cursor {
                hubs.remove(hub_id)
            } else {
                None
            };
            let target = slot.as_mut().or_else(|| hubs.get_mut(hub_id));
            let existed = target.is_some() || old_gen.is_some();
            let join = target.and_then(|s| {
                let _ = s.cancel_tx.send(true);
                s.join.take()
            });
            (join, existed)
        };
        let mut guard = StopSlotGuard {
            pool: self,
            hub_id,
            clear_cursor,
            old_gen: old_gen.unwrap_or(0),
            existed,
            join: slot_join,
            finished: false,
        };
        if let Some(join) = guard.join.as_mut() {
            if tokio::time::timeout(Duration::from_secs(2), &mut *join)
                .await
                .is_err()
            {
                join.abort();
                let _ = join.await;
            }
            guard.join = None;
        }
        guard.finish();
        existed
    }
}

fn emit_disconnected(bus: &EventBus, conn_gen: u64, hub_id: &str) {
    bus.send(
        conn_gen,
        HubEvent::StateChanged {
            hub_id: hub_id.to_owned(),
            state: ConnectionState::Disconnected { reason: None },
        },
    );
}

/// 保证 `connect_locked` 在等待旧槽位退出期间被取消时，不会遗留僵尸 `active_gens` 或令 UI 卡死 `Connected`。
struct ConnectGuard<'a> {
    pool: &'a HubPool,
    hub_id: &'a str,
    conn_gen: u64,
    had_existing: bool,
    committed: bool,
}

impl Drop for ConnectGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut gens = lock(&self.pool.active_gens);
        if gens.get(self.hub_id).copied() == Some(self.conn_gen) {
            gens.remove(self.hub_id);
        }
        drop(gens);
        let mut hubs = lock(&self.pool.hubs);
        if hubs.get(self.hub_id).is_some_and(|s| s.join.is_none()) {
            hubs.remove(self.hub_id);
        }
        drop(hubs);
        if self.had_existing {
            emit_disconnected(&self.pool.events_tx, self.conn_gen, self.hub_id);
        }
    }
}

/// 保证 `stop_hub_locked` 在等待旧任务退出期间被取消时，仍能中止旧任务、清游标并补发 `Disconnected`。
struct StopSlotGuard<'a> {
    pool: &'a HubPool,
    hub_id: &'a str,
    clear_cursor: bool,
    old_gen: u64,
    existed: bool,
    join: Option<JoinHandle<()>>,
    finished: bool,
}

impl StopSlotGuard<'_> {
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(join) = self.join.take() {
            join.abort();
        }
        if self.clear_cursor {
            lock(&self.pool.cursors).remove(self.hub_id);
            lock(&self.pool.hub_names).remove(self.hub_id);
            lock(&self.pool.hub_lan_urls).remove(self.hub_id);
            if self.existed {
                emit_disconnected(&self.pool.events_tx, self.old_gen, self.hub_id);
            }
        }
    }
}

impl Drop for StopSlotGuard<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

fn epoch_is_live(state_rx: &watch::Receiver<(ConnectionState, u64)>, epoch: u64) -> bool {
    let snap = state_rx.borrow();
    matches!(snap.0, ConnectionState::Connected { .. }) && snap.1 == epoch
}

async fn wait_epoch_ended(state_rx: &mut watch::Receiver<(ConnectionState, u64)>, epoch: u64) {
    let _ = state_rx
        .wait_for(|(state, cur)| {
            !matches!(state, ConnectionState::Connected { .. }) || *cur != epoch
        })
        .await;
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
#[path = "pool/fix2_tests.rs"]
mod fix2_tests;

#[cfg(test)]
#[path = "pool/test_helpers.rs"]
mod test_helpers;

#[cfg(test)]
mod tests;
