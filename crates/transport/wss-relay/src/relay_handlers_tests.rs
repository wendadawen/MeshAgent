//! `hub_control` 公平调度回归测试：持续 `/link` Accept 通知不得通过 `biased;` 饿死 `Unlock`。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{HubCommand, RelayControlNotice};
use tokio::io::duplex;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::super::{ActiveLink, HubEntry, RelayConfig, RelayState};
use super::{HUB_NOTICE_QUEUE, hub_control};
use crate::guard::IpGuard;

#[tokio::test]
async fn hub_control_notice_flood_does_not_starve_unlock() {
    let state = Arc::new(RelayState::new(RelayConfig::default()));
    let (tx, rx) = mpsc::channel(HUB_NOTICE_QUEUE);
    let (stop_tx, _stop_rx) = oneshot::channel();
    let hub_slot = Arc::new(Semaphore::new(1))
        .try_acquire_owned()
        .expect("slot");
    state.lock_hubs().insert(
        "hub-fair".to_owned(),
        HubEntry {
            generation: 1,
            slot: hub_slot,
            stop: stop_tx,
            tx: tx.clone(),
        },
    );
    let ip_permit = Arc::new(IpGuard::default())
        .try_enter_link("127.0.0.1".parse().expect("ip"))
        .expect("ip permit");
    let budget = Arc::new(AtomicUsize::new(1024));
    state.lock_links().insert(
        "conn-fair-1".to_owned(),
        ActiveLink {
            node_id: "hub-fair".to_owned(),
            hub_gen: 1,
            waiter: None,
            budget: Arc::clone(&budget),
            unauth: ip_permit.unauth_lease(),
        },
    );

    let (hub_io, server_io) = duplex(64 * 1024);
    let mut hub_ws = WebSocketStream::from_raw_socket(hub_io, Role::Client, None).await;
    let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let ctrl_state = Arc::clone(&state);
    let ctrl_task = tokio::spawn(async move {
        hub_control(server_ws, "hub-fair", 1, &ctrl_state, rx).await;
    });

    let flood = tokio::spawn(async move {
        let notice = serde_json::to_string(&RelayControlNotice::Accept {
            conn_id: "flood".to_owned(),
        })
        .expect("serialize");
        while tx.send(notice.clone()).await.is_ok() {}
    });
    let unlock = serde_json::to_string(&HubCommand::Unlock {
        conn_id: "conn-fair-1".to_owned(),
    })
    .expect("serialize unlock");
    hub_ws
        .send(Message::Text(unlock.into()))
        .await
        .expect("send unlock");

    let ack_ok = timeout(Duration::from_secs(2), async {
        while let Some(Ok(Message::Text(text))) = hub_ws.next().await {
            if let Ok(RelayControlNotice::UnlockAck { conn_id, ok }) =
                serde_json::from_str::<RelayControlNotice>(&text)
                && conn_id == "conn-fair-1"
            {
                return ok;
            }
        }
        false
    })
    .await
    .expect("持续 Accept 通知不得饿死 Unlock");
    assert!(ack_ok);
    assert_eq!(budget.load(Ordering::Acquire), usize::MAX);

    let _ = state.shutdown.send(true);
    flood.abort();
    let _ = timeout(Duration::from_secs(2), ctrl_task).await;
}
