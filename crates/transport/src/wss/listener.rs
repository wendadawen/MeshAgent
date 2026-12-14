//! Hub 侧 WSS 中继监听器。
//!
//! 主动维持到中继 `/hub` 的控制长连接（显式 `rustls` TLS + 16 KiB 紧凑帧上限），
//! 收到新 Link 接入通知后校验 `conn_id` 并按需打开 `/bridge` 完成 Noise XX 握手，
//! 建链期间读流量封顶在 64 KiB；仅当网关层完成 244-bit Link 鉴权后，才经由已认证的 `/hub`
//! 控制通道向中继发送 `{"type":"unlock","conn_id":"..."}` 并等待中继确认放开大帧限额。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::shared::{
    HubCommand, RelayControlNotice, WS_WRITE_TIMEOUT, control_ws_config, ws_config,
};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel, connect_client_ws};

use super::{build_relay_request, sanitize_relay_url_for_pairing, validate_relay_url};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const UNLOCK_QUEUE_CAPACITY: usize = 256;
const MAX_PENDING_UNLOCKS: usize = 256;
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_INFLIGHT_BRIDGES: usize = 64;
/// 单条 `/bridge` 建桥 + Noise XX 握手合并总超时，防止半开建桥长期占槽。
const BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
/// 控制连接至少稳定存活此时长后才重置退避，防止被秒踢时以 1 次/秒高频自旋。
const MIN_HEALTHY_DURATION: Duration = Duration::from_secs(30);
const MAX_CONN_ID_LEN: usize = 128;

struct UnlockRequest {
    conn_id: String,
    ack: oneshot::Sender<bool>,
}

/// Hub 侧 WSS 中继监听器（主动维持 `/hub` 控制通道并按通知建桥完成 Noise XX 握手）。
pub struct WssListener {
    display_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl WssListener {
    pub fn connect(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
    ) -> Result<Self, TransportError> {
        Self::connect_inner(relay_url, node_id, keypair, None)
    }

    #[cfg(test)]
    pub(super) fn connect_with_tls(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
        tls_cfg: Arc<rustls::ClientConfig>,
    ) -> Result<Self, TransportError> {
        Self::connect_inner(relay_url, node_id, keypair, Some(tls_cfg))
    }

    fn connect_inner(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
        tls_cfg: Option<Arc<rustls::ClientConfig>>,
    ) -> Result<Self, TransportError> {
        let normalized = validate_relay_url(relay_url)?;
        let display_addr = sanitize_relay_url_for_pairing(&normalized);
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let task = tokio::spawn(hub_control_loop(normalized, node_id, keypair, tls_cfg, tx));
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

fn is_valid_conn_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_CONN_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic())
}

fn jitter_ms(max_ms: u64) -> Duration {
    if max_ms == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    Duration::from_millis(nanos % max_ms)
}

async fn hub_control_loop(
    relay_url: String,
    node_id: String,
    keypair: Arc<NoiseKeypair>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_BRIDGES));
    // 托管所有在途建桥任务，避免控制连接抖动误杀健康建桥，且监听器释放时统一取消无泄漏。
    let mut bridges = tokio::task::JoinSet::new();
    let mut backoff = INITIAL_BACKOFF;
    let relay_label = sanitize_relay_url_for_pairing(&relay_url);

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
        let connected = connect_client_ws(
            hub_req,
            control_ws_config(),
            tls_cfg.clone(),
            usize::MAX,
            true,
            &relay_label,
        )
        .await;
        let connected_at = Instant::now();
        match connected {
            Ok((mut ws, _budget)) => {
                info!(relay = %relay_label, "已连接 WSS 中继");

                const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(65);
                // 只有中继入站帧能证明连接存活，本地放行请求不续期。
                let mut read_deadline = Instant::now() + CONTROL_READ_TIMEOUT;
                // 队列和回执只属于本次控制连接。退出循环时丢弃两者，立即唤醒排队中和等待确认的调用方。
                let (unlock_tx, mut unlock_rx) =
                    mpsc::channel::<UnlockRequest>(UNLOCK_QUEUE_CAPACITY);
                let mut pending = HashMap::<String, oneshot::Sender<bool>>::new();
                loop {
                    tokio::select! {
                        _ = tx.closed() => return,
                        Some(_) = bridges.join_next(), if !bridges.is_empty() => {}
                        _ = sleep_until(read_deadline) => {
                            debug!("WSS 中继控制连接心跳超时，准备重连");
                            break;
                        }
                        Some(UnlockRequest { conn_id, ack }) = unlock_rx.recv() => {
                            if ack.is_closed() {
                                continue;
                            }
                            // 清除已超时或取消的等待者，避免未返回回执的中继耗尽名额。
                            pending.retain(|_, waiter| !waiter.is_closed());
                            if pending.len() >= MAX_PENDING_UNLOCKS || pending.contains_key(&conn_id) {
                                let _ = ack.send(false);
                                continue;
                            }
                            pending.insert(conn_id.clone(), ack);
                            let Ok(text) = serde_json::to_string(&HubCommand::Unlock { conn_id }) else {
                                break;
                            };
                            if !matches!(
                                timeout_at(read_deadline.min(Instant::now() + UNLOCK_TIMEOUT), ws.send(Message::Text(text.into()))).await,
                                Ok(Ok(()))
                            ) {
                                break;
                            }
                        }
                        item = ws.next() => {
                            let msg = match item {
                                Some(Ok(msg)) => msg,
                                Some(Err(err)) => {
                                    debug!(error = %err, "WSS 中继控制连接断开");
                                    break;
                                }
                                None => break,
                            };
                            read_deadline = Instant::now() + CONTROL_READ_TIMEOUT;
                            match msg {
                                Message::Text(text) => match serde_json::from_str::<RelayControlNotice>(&text) {
                                    Ok(RelayControlNotice::UnlockAck { conn_id, ok }) => {
                                        if let Some(ack) = pending.remove(&conn_id) {
                                            let _ = ack.send(ok);
                                        }
                                    }
                                    Ok(RelayControlNotice::Accept { conn_id }) => {
                                        if !is_valid_conn_id(&conn_id) {
                                            warn!("忽略非法的中继连接编号");
                                            continue;
                                        }
                                        let Ok(permit) = Arc::clone(&inflight).try_acquire_owned() else {
                                            warn!(%conn_id, "中继并发建桥已达上限，已忽略过载请求");
                                            continue;
                                        };
                                        let relay = relay_url.clone();
                                        let kp = Arc::clone(&keypair);
                                        let tls = tls_cfg.clone();
                                        let tx = tx.clone();
                                        let u_tx = unlock_tx.clone();
                                        bridges.spawn(async move {
                                            let _permit = permit;
                                            bridge_and_enqueue(relay, conn_id, kp, tls, tx, u_tx).await;
                                        });
                                    }
                                    Err(_) => {}
                                },
                                Message::Ping(_) => {
                                    // tungstenite 已自动排队 Pong，限时刷出即可；超时或底层写错均立即重连。
                                    if !matches!(
                                        tokio::time::timeout(WS_WRITE_TIMEOUT, ws.flush()).await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                }
                                Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                                Message::Close(_) => break,
                            }
                        }
                    }
                }
                if connected_at.elapsed() >= MIN_HEALTHY_DURATION {
                    backoff = INITIAL_BACKOFF;
                }
            }
            Err(err) => {
                debug!(
                    relay = %relay_label,
                    error = %err,
                    retry_secs = backoff.as_secs(),
                    "连接 WSS 中继失败，稍后重试"
                );
            }
        }
        if tx.is_closed() {
            break;
        }
        sleep_until(Instant::now() + backoff + jitter_ms(500)).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn request_unlock(
    tx: mpsc::Sender<UnlockRequest>,
    conn_id: String,
) -> Result<(), TransportError> {
    // 同一截止时间覆盖等待队列空位、实际写入及中继确认，避免拥塞时无限阻塞握手。
    tokio::time::timeout(UNLOCK_TIMEOUT, async {
        let (ack, rx) = oneshot::channel();
        tx.send(UnlockRequest { conn_id, ack })
            .await
            .map_err(|_| TransportError::Io("中继控制通道已关闭，无法投递放行请求".into()))?;
        match rx.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(TransportError::Io("中继拒绝放行大帧".into())),
            Err(_) => Err(TransportError::Io("等待放行确认时中继控制通道断开".into())),
        }
    })
    .await
    .map_err(|_| TransportError::Io("等待中继放行大帧超时".into()))?
}

async fn bridge_and_enqueue(
    relay_url: String,
    conn_id: String,
    keypair: Arc<NoiseKeypair>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    tx: mpsc::Sender<Box<dyn Channel>>,
    unlock_tx: mpsc::Sender<UnlockRequest>,
) {
    let display = sanitize_relay_url_for_pairing(&relay_url);
    let bridge_req = match build_relay_request(&relay_url, "bridge", "conn_id", &conn_id) {
        Ok(req) => req,
        Err(err) => {
            debug!(%conn_id, error = %err, "构造桥接请求失败");
            return;
        }
    };
    let cid_log = conn_id.clone();
    let result = tokio::time::timeout(BRIDGE_HANDSHAKE_TIMEOUT, async move {
        let (socket, budget) = connect_client_ws(
            bridge_req,
            ws_config(),
            tls_cfg,
            PRE_AUTH_READ_LIMIT,
            true,
            &display,
        )
        .await
        .map_err(|err| format!("打开中继桥接连接失败: {err}"))?;
        let raw: Box<dyn Channel> = Box::new(WsChannel::new(
            socket,
            format!("relay:{conn_id}"),
            budget,
            Some(Box::new(move || {
                Box::pin(request_unlock(unlock_tx.clone(), conn_id.clone()))
            })),
        ));
        handshake_responder(raw, &keypair)
            .await
            .map_err(|err| format!("中继通道 Noise 握手失败: {err}"))
    })
    .await;

    match result {
        Ok(Ok(enc)) => {
            if tx.try_send(Box::new(enc)).is_err() {
                warn!(conn_id = %cid_log, "中继接入队列已满，已丢弃连接");
            }
        }
        Ok(Err(reason)) => {
            debug!(conn_id = %cid_log, "{reason}");
        }
        Err(_) => {
            debug!(conn_id = %cid_log, "中继建桥与 Noise 握手总超时，已丢弃连接");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_unlock_queue_waits_for_capacity_and_closed_queue_fails() {
        let (tx, mut rx) = mpsc::channel(1);
        let permit = tx.reserve().await.expect("占满队列");
        let request = request_unlock(tx.clone(), "等待空位".into());
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        drop(permit);
        let responder = async {
            let next = rx.recv().await.expect("队列恢复后应投递请求");
            assert_eq!(next.conn_id, "等待空位");
            next.ack.send(true).expect("确认放行");
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(request, responder)
        })
        .await
        .expect("未能在队列恢复后放行");
        result.expect("放行");
        drop(rx);
        assert!(matches!(
            request_unlock(tx, "控制连接已断开".into()).await,
            Err(TransportError::Io(_))
        ));
    }
}
