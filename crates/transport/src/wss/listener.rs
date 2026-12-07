//! Hub 侧 WSS 中继监听器。
//!
//! 主动维持到中继 `/hub` 的控制长连接，收到新 Link 接入通知后按需打开 `/bridge`
//! 并完成 Noise XX 端到端加密握手，最后以标准 `Listener::accept` 交给网关层。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{WsChannel, ws_config};

use super::{build_relay_request, sanitize_relay_url_for_pairing, validate_relay_url};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const MAX_INFLIGHT_BRIDGES: usize = 32;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct RelayNotice {
    #[serde(rename = "type")]
    kind: String,
    conn_id: Option<String>,
}

pub(super) struct WssListener {
    display_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl WssListener {
    pub(super) fn connect(
        relay_url: &str,
        node_id: String,
        keypair: NoiseKeypair,
    ) -> Result<Self, TransportError> {
        let normalized = validate_relay_url(relay_url)?;
        let display_addr = sanitize_relay_url_for_pairing(&normalized);
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let task = tokio::spawn(hub_control_loop(normalized, node_id, keypair, tx));
        Ok(Self {
            display_addr,
            incoming: Mutex::new(rx),
            task,
        })
    }
}

impl Drop for WssListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn hub_control_loop(
    relay_url: String,
    node_id: String,
    keypair: NoiseKeypair,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_BRIDGES));
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if tx.is_closed() {
            break;
        }
        let hub_req = match build_relay_request(&relay_url, "hub", "node_id", &node_id) {
            Ok(req) => req,
            Err(err) => {
                warn!(error = %err, "构造中继控制请求失败，停止监听");
                return;
            }
        };
        let connected = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(hub_req, Some(ws_config()), false),
        )
        .await;
        match connected {
            Ok(Ok((mut ws, _))) => {
                info!(relay = %sanitize_relay_url_for_pairing(&relay_url), "已连接 WSS 中继");
                backoff = INITIAL_BACKOFF;

                const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(60);
                const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
                loop {
                    if tx.is_closed() {
                        let _ = ws.close(None).await;
                        return;
                    }
                    let item = match tokio::time::timeout(CONTROL_READ_TIMEOUT, ws.next()).await {
                        Ok(Some(item)) => item,
                        Ok(None) => break,
                        Err(_) => {
                            debug!("WSS 中继控制连接心跳超时，准备重连");
                            break;
                        }
                    };
                    match item {
                        Ok(Message::Text(text)) => {
                            if let Ok(notice) = serde_json::from_str::<RelayNotice>(&text)
                                && notice.kind == "accept"
                                && let Some(conn_id) = notice.conn_id
                            {
                                let Ok(permit) = Arc::clone(&inflight).try_acquire_owned() else {
                                    warn!(%conn_id, "中继并发建桥已达上限，已忽略过载请求");
                                    continue;
                                };
                                let relay = relay_url.clone();
                                let kp = keypair.clone();
                                let tx = tx.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    bridge_and_enqueue(relay, conn_id, kp, tx).await;
                                });
                            }
                        }
                        Ok(Message::Ping(payload)) => {
                            if tokio::time::timeout(
                                CONTROL_WRITE_TIMEOUT,
                                ws.send(Message::Pong(payload)),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => {}
                        Ok(Message::Close(_)) => break,
                        Err(err) => {
                            debug!(error = %err, "WSS 中继控制连接断开");
                            break;
                        }
                    }
                }
            }
            Ok(Err(err)) => {
                debug!(
                    relay = %sanitize_relay_url_for_pairing(&relay_url),
                    error = %err,
                    retry_secs = backoff.as_secs(),
                    "连接 WSS 中继失败，稍后重试"
                );
            }
            Err(_) => {
                debug!(
                    relay = %sanitize_relay_url_for_pairing(&relay_url),
                    retry_secs = backoff.as_secs(),
                    "连接 WSS 中继超时，稍后重试"
                );
            }
        }
        if tx.is_closed() {
            break;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn bridge_and_enqueue(
    relay_url: String,
    conn_id: String,
    keypair: NoiseKeypair,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let bridge_req = match build_relay_request(&relay_url, "bridge", "conn_id", &conn_id) {
        Ok(req) => req,
        Err(err) => {
            debug!(%conn_id, error = %err, "构造桥接请求失败");
            return;
        }
    };
    let connected = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(bridge_req, Some(ws_config()), false),
    )
    .await;
    let (socket, _) = match connected {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            debug!(%conn_id, error = %err, "打开中继桥接连接失败");
            return;
        }
        Err(_) => {
            debug!(%conn_id, "打开中继桥接连接超时");
            return;
        }
    };
    let raw: Box<dyn Channel> =
        Box::new(WsChannel::from_client(socket, format!("relay:{conn_id}")));
    match handshake_responder(raw, &keypair).await {
        Ok(enc) => {
            if tx.try_send(Box::new(enc)).is_err() {
                warn!(%conn_id, "中继接入队列已满，已丢弃连接");
            }
        }
        Err(err) => {
            debug!(%conn_id, error = %err, "中继通道 Noise 握手失败");
        }
    }
}

#[async_trait]
impl Listener for WssListener {
    async fn accept(&self) -> Result<Box<dyn Channel>, TransportError> {
        let mut rx = self.incoming.lock().await;
        rx.recv().await.ok_or(TransportError::Closed)
    }

    fn local_addr(&self) -> String {
        self.display_addr.clone()
    }
}
