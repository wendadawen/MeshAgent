//! `HubPool` 测试专用注入与广播辅助方法（仅 `#[cfg(test)]` 编译）。

use super::*;

impl HubPool {
    pub(crate) fn insert_test_slot(
        &self,
        hub_id: &str,
        state: ConnectionState,
    ) -> mpsc::Receiver<PendingRpc> {
        self.insert_test_slot_with_state(hub_id, state).0
    }

    pub(crate) fn insert_test_slot_with_state(
        &self,
        hub_id: &str,
        state: ConnectionState,
    ) -> (mpsc::Receiver<PendingRpc>, TestStateTx) {
        let conn_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        lock(&self.active_gens).insert(hub_id.to_owned(), conn_gen);
        if let ConnectionState::Connected { ref server, .. } = state {
            let name = server.name.trim();
            if !name.is_empty() {
                let rev = crate::store::next_name_rev();
                lock(&self.hub_names).insert(hub_id.to_owned(), (rev, name.to_owned()));
            }
        }
        let mut hubs = lock(&self.hubs);
        let (cancel_tx, _) = watch::channel(false);
        let (wake_tx, _) = watch::channel(crate::conn::WakeSignal::default());
        let (state_tx, state_rx) = watch::channel((state, 1));
        let state_tx = Arc::new(state_tx);
        lock(&self.test_state_txs).insert(hub_id.to_owned(), Arc::clone(&state_tx));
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
                join: Some(join),
            },
        ) && let Some(old_join) = old.join
        {
            old_join.abort();
        }
        (rpc_rx, state_tx)
    }

    pub(crate) fn remove_test_slot(&self, hub_id: &str) {
        lock(&self.active_gens).remove(hub_id);
        lock(&self.hub_names).remove(hub_id);
        lock(&self.test_state_txs).remove(hub_id);
        if let Some(slot) = lock(&self.hubs).remove(hub_id)
            && let Some(join) = slot.join
        {
            join.abort();
        }
    }

    pub(crate) fn send_test_state(&self, hub_id: &str, state: ConnectionState) {
        let slot_gen = self.active_slot_gen(hub_id).unwrap_or(0);
        self.send_test_state_with_gen(hub_id, slot_gen, state);
    }

    pub(crate) fn send_test_state_with_gen(
        &self,
        hub_id: &str,
        slot_gen: u64,
        state: ConnectionState,
    ) {
        self.events_tx.send(
            slot_gen,
            HubEvent::StateChanged {
                hub_id: hub_id.to_owned(),
                state,
            },
        );
    }

    pub(crate) fn send_test_envelope(
        &self,
        hub_id: &str,
        seq: u64,
        session_id: Option<&str>,
        event: mesh_protocol::Event,
    ) {
        let slot_gen = self.active_slot_gen(hub_id).unwrap_or(0);
        self.send_test_envelope_with_gen(hub_id, slot_gen, seq, session_id, event);
    }

    pub(crate) fn send_test_envelope_with_gen(
        &self,
        hub_id: &str,
        slot_gen: u64,
        seq: u64,
        session_id: Option<&str>,
        event: mesh_protocol::Event,
    ) {
        // 与真实 ConnMachine::on_event 一致：在广播非零序号事件前同步推进槽位 Connected.latest_seq 快照。
        if seq > 0
            && self.active_slot_gen(hub_id) == Some(slot_gen)
            && let Some(state_tx) = lock(&self.test_state_txs).get(hub_id).cloned()
        {
            state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected { latest_seq, .. } = state
                    && seq > *latest_seq
                {
                    *latest_seq = seq;
                }
            });
        }
        self.events_tx.send(
            slot_gen,
            HubEvent::Envelope {
                hub_id: hub_id.to_owned(),
                envelope: mesh_protocol::EventEnvelope {
                    seq,
                    ts: 0,
                    session_id: session_id.map(str::to_owned),
                    event,
                },
            },
        );
    }

    pub(crate) fn send_test_stream_lagged(&self, hub_id: &str, latest_seq: u64) {
        let slot_gen = self.active_slot_gen(hub_id).unwrap_or(0);
        // 与真实 ConnMachine::on_stream_resync 一致：广播 StreamLagged 前同步更新 Connected.latest_seq 快照。
        if let Some(state_tx) = lock(&self.test_state_txs).get(hub_id).cloned() {
            state_tx.send_modify(|(state, _)| {
                if let ConnectionState::Connected {
                    latest_seq: state_seq,
                    ..
                } = state
                {
                    *state_seq = latest_seq;
                }
            });
        }
        self.events_tx.send(
            slot_gen,
            HubEvent::StreamLagged {
                hub_id: hub_id.to_owned(),
                latest_seq,
            },
        );
    }

    pub(crate) fn broadcast_test_lag(&self, hub_id: &str) {
        let slot_gen = self.active_slot_gen(hub_id).unwrap_or(0);
        for idx in 0..(EVENTS_BROADCAST_CAP + 16) {
            self.events_tx.send(
                slot_gen,
                HubEvent::Envelope {
                    hub_id: hub_id.to_owned(),
                    envelope: mesh_protocol::EventEnvelope {
                        seq: 0,
                        ts: idx as i64,
                        session_id: None,
                        event: mesh_protocol::Event::BgTasksChanged,
                    },
                },
            );
        }
    }
}

use mesh_protocol::{ClientFrame, PROTOCOL_VERSION, ServerFrame, ServerInfo};
use mesh_transport::{Channel, LanListener, Listener, NoiseKeypair};
use tokio::time::timeout;

pub(super) fn server_info() -> ServerInfo {
    ServerInfo {
        node_id: "node-1".into(),
        name: "dev".into(),
        version: "0.1.0".into(),
        platform: "test".into(),
        data_dir: "/tmp/.meshagent".into(),
        log_path: "/tmp/.meshagent/server.log".into(),
    }
}

pub(super) async fn write_frame(channel: &dyn Channel, frame: &ServerFrame) {
    let bytes = serde_json::to_vec(frame).expect("编码服务端帧");
    channel.send(bytes).await.expect("发送服务端帧");
}

pub(super) async fn read_frame(channel: &dyn Channel) -> ClientFrame {
    let bytes = timeout(Duration::from_secs(2), channel.recv())
        .await
        .expect("读帧超时")
        .expect("读帧失败")
        .expect("对端关闭");
    serde_json::from_slice(&bytes).expect("解码客户端帧")
}

pub(super) async fn next_event(rx: &mut broadcast::Receiver<HubEvent>) -> HubEvent {
    loop {
        match rx.recv().await {
            Ok(event) => return event,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(err) => panic!("订阅关闭: {err}"),
        }
    }
}

pub(super) async fn local_hub(hub_id: &str, name: &str) -> (LanListener, HubConfig) {
    let keys = Arc::new(NoiseKeypair::generate().expect("生成密钥"));
    let key = keys.public_base64();
    let listener = LanListener::bind("127.0.0.1:0", keys).await.expect("监听");
    let config = HubConfig {
        hub_id: hub_id.into(),
        name: name.into(),
        lan_urls: vec![format!("ws://{}", listener.local_addr())],
        relay_url: None,
        hub_pub_key: Some(key),
        token: Some("tok".into()),
        network_mode: crate::traits::NetworkMode::LanOnly,
    };
    (listener, config)
}

pub(super) async fn accept_hello(listener: &LanListener) -> Box<dyn Channel> {
    let ch = timeout(Duration::from_secs(2), listener.accept())
        .await
        .expect("等待连接超时")
        .expect("接入");
    assert!(matches!(
        read_frame(ch.as_ref()).await,
        ClientFrame::Hello { .. }
    ));
    ch
}

pub(super) fn welcome(node_id: &str, latest_seq: u64) -> ServerFrame {
    ServerFrame::Welcome {
        protocol_version: PROTOCOL_VERSION,
        server: ServerInfo {
            node_id: node_id.into(),
            ..server_info()
        },
        latest_seq,
        link: None,
        lan_addrs: Vec::new(),
    }
}

pub(super) async fn wait_event(
    rx: &mut broadcast::Receiver<HubEvent>,
    pred: impl Fn(&HubEvent) -> bool,
) {
    timeout(Duration::from_secs(2), async {
        while !pred(&next_event(rx).await) {}
    })
    .await
    .expect("等待连接状态超时");
}

pub(super) async fn wait_connected(rx: &mut broadcast::Receiver<HubEvent>) {
    wait_event(rx, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Connected { .. },
                ..
            }
        )
    })
    .await;
}

pub(super) async fn wait_reconnecting(rx: &mut broadcast::Receiver<HubEvent>, expected: u32) {
    wait_event(rx, |ev| {
        matches!(
            ev,
            HubEvent::StateChanged {
                state: ConnectionState::Reconnecting { attempt },
                ..
            } if *attempt == expected
        )
    })
    .await;
}
