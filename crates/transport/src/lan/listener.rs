//! 局域网 WebSocket 接入监听器（支持可选 Noise XX 端到端加密握手）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{WsChannel, ws_config};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const MAX_INFLIGHT_HANDSHAKES: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);

pub(super) struct LanListener {
    local_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl LanListener {
    pub(super) async fn bind(
        bind_addr: &str,
        keypair: Option<NoiseKeypair>,
    ) -> Result<Self, TransportError> {
        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|err| TransportError::Bind(err.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| TransportError::Bind(err.to_string()))?
            .to_string();
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let task = tokio::spawn(accept_tcp_loop(listener, keypair, tx));
        Ok(Self {
            local_addr,
            incoming: Mutex::new(rx),
            task,
        })
    }
}

impl Drop for LanListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept_tcp_loop(
    listener: TcpListener,
    keypair: Option<NoiseKeypair>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let handshakes = Arc::new(Semaphore::new(MAX_INFLIGHT_HANDSHAKES));
    loop {
        if tx.is_closed() {
            break;
        }
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!("TCP 接入暂遇错误，稍后继续监听: {err}");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&handshakes).try_acquire_owned() else {
            tracing::warn!(%peer, "局域网并发握手已达上限，已拒绝新连接");
            continue;
        };
        let tx = tx.clone();
        let keypair = keypair.clone();
        tokio::spawn(async move {
            let _permit = permit;
            upgrade_and_enqueue(stream, peer.to_string(), keypair, tx).await;
        });
    }
}

/// 单独协程完成 WebSocket 升级与 Noise XX 握手，避免裸 TCP 探活或异常客户端阻塞主监听循环。
async fn upgrade_and_enqueue(
    stream: TcpStream,
    peer: String,
    keypair: Option<NoiseKeypair>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let _ = stream.set_nodelay(true);
    let upgraded = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_async_with_config(stream, Some(ws_config())),
    )
    .await;
    let socket = match upgraded {
        Ok(Ok(socket)) => socket,
        Ok(Err(err)) => {
            tracing::debug!(%peer, "忽略非 WebSocket 或提前断开的连接: {err}");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "WebSocket 握手超时，已丢弃连接");
            return;
        }
    };

    let raw: Box<dyn Channel> = Box::new(WsChannel::from_server(socket, peer.clone()));
    let channel: Box<dyn Channel> = match keypair {
        Some(kp) => match handshake_responder(raw, &kp).await {
            Ok(enc) => Box::new(enc),
            Err(err) => {
                tracing::debug!(%peer, "局域网 Noise 握手失败，已丢弃连接: {err}");
                return;
            }
        },
        None => raw,
    };
    if tx.try_send(channel).is_err() {
        tracing::warn!(%peer, "局域网接入队列已满，已丢弃连接");
    }
}

#[async_trait]
impl Listener for LanListener {
    async fn accept(&self) -> Result<Box<dyn Channel>, TransportError> {
        let mut rx = self.incoming.lock().await;
        rx.recv().await.ok_or(TransportError::Closed)
    }

    fn local_addr(&self) -> String {
        self.local_addr.clone()
    }
}
