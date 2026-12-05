//! 局域网 WebSocket 接入监听器。

use std::time::Duration;

use async_trait::async_trait;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::traits::{Channel, Listener, TransportError};

use super::channel::LanChannel;

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);

pub(super) struct LanListener {
    local_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl LanListener {
    pub(super) async fn bind(bind_addr: &str) -> Result<Self, TransportError> {
        let listener = TcpListener::bind(bind_addr)
            .await
            .map_err(|err| TransportError::Bind(err.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| TransportError::Bind(err.to_string()))?
            .to_string();
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let task = tokio::spawn(accept_tcp_loop(listener, tx));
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

async fn accept_tcp_loop(listener: TcpListener, tx: mpsc::Sender<Box<dyn Channel>>) {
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
        let tx = tx.clone();
        tokio::spawn(async move {
            upgrade_and_enqueue(stream, peer.to_string(), tx).await;
        });
    }
}

/// 单独协程完成 WebSocket 握手，避免裸 TCP 探活或异常客户端拖垮主监听循环。
async fn upgrade_and_enqueue(
    stream: TcpStream,
    peer: String,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let upgraded = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_async(stream),
    )
    .await;
    match upgraded {
        Ok(Ok(socket)) => {
            let channel: Box<dyn Channel> = Box::new(LanChannel::from_server(socket, peer));
            let _ = tx.send(channel).await;
        }
        Ok(Err(err)) => {
            tracing::debug!(%peer, "忽略非 WebSocket 或提前断开的连接: {err}");
        }
        Err(_) => {
            tracing::debug!(%peer, "WebSocket 握手超时，已丢弃连接");
        }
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
