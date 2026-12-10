//! Hub 侧 WSS 中继监听器。
//!
//! 主动维持到中继 `/hub` 的控制长连接（显式 `rustls` TLS + 16 KiB 紧凑帧上限），
//! 收到新 Link 接入通知后校验 `conn_id` 并按需打开 `/bridge` 完成 Noise XX 握手，
//! 建链期间读流量封顶在 64 KiB；仅当网关层完成 244-bit Link 鉴权后，才经由已认证的 `/hub`
//! 控制通道向中继发送 `{"type":"unlock","conn_id":"..."}` 放开大帧限额。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel, connect_client_ws, control_ws_config, ws_config};

use super::{build_relay_request, sanitize_relay_url_for_pairing, validate_relay_url};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const UNLOCK_QUEUE_CAPACITY: usize = 256;
const MAX_PENDING_UNLOCKS: usize = 256;
const MAX_INFLIGHT_BRIDGES: usize = 64;
/// 单条 `/bridge` 建桥 + Noise XX 握手合并总超时，防止半开建桥长期占槽。
const BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
/// 控制连接至少稳定存活此时长后才重置退避，防止被秒踢时以 1 次/秒高频自旋。
const MIN_HEALTHY_DURATION: Duration = Duration::from_secs(30);
const MAX_CONN_ID_LEN: usize = 128;

#[derive(Deserialize)]
struct RelayNotice {
    #[serde(rename = "type")]
    kind: String,
    conn_id: Option<String>,
}

#[derive(Serialize)]
struct UnlockNotice<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    conn_id: &'a str,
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
    let (unlock_tx, mut unlock_rx) = mpsc::channel::<String>(UNLOCK_QUEUE_CAPACITY);
    let mut pending_unlocks: VecDeque<String> = VecDeque::new();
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

                const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(60);
                const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
                // 控制通道重连成功后，优先补发此前因断线滞留的 unlock 指令。
                let mut flush_ok = true;
                while let Some(conn_id) = pending_unlocks.front() {
                    let text = serde_json::to_string(&UnlockNotice {
                        kind: "unlock",
                        conn_id,
                    });
                    let sent_ok = match text {
                        Ok(text) => matches!(
                            tokio::time::timeout(
                                CONTROL_WRITE_TIMEOUT,
                                ws.send(Message::Text(text.into())),
                            )
                            .await,
                            Ok(Ok(()))
                        ),
                        Err(_) => false,
                    };
                    if sent_ok {
                        pending_unlocks.pop_front();
                    } else {
                        flush_ok = false;
                        break;
                    }
                }
                if flush_ok {
                    loop {
                        if tx.is_closed() {
                            let _ = ws.close(None).await;
                            return;
                        }
                        tokio::select! {
                            maybe_unlock = unlock_rx.recv() => {
                                let Some(conn_id) = maybe_unlock else { break; };
                                let ok = serde_json::to_string(&UnlockNotice {
                                    kind: "unlock",
                                    conn_id: &conn_id,
                                })
                                .ok()
                                .map(|text| ws.send(Message::Text(text.into())));
                                let sent_ok = match ok {
                                    Some(fut) => matches!(
                                        tokio::time::timeout(CONTROL_WRITE_TIMEOUT, fut).await,
                                        Ok(Ok(()))
                                    ),
                                    None => false,
                                };
                                if !sent_ok {
                                    // 发送失败则暂存以便控制连接重连后补发，绝不静默丢弃已认证通道的放行通知。
                                    if pending_unlocks.len() >= MAX_PENDING_UNLOCKS {
                                        pending_unlocks.pop_front();
                                    }
                                    pending_unlocks.push_back(conn_id);
                                    break;
                                }
                            }
                            item = tokio::time::timeout(CONTROL_READ_TIMEOUT, ws.next()) => {
                                let item = match item {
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
                                            if !is_valid_conn_id(&conn_id) {
                                                warn!("忽略非法的 RelayNotice conn_id");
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
                                            tokio::spawn(async move {
                                                let _permit = permit;
                                                bridge_and_enqueue(relay, conn_id, kp, tls, tx, u_tx).await;
                                            });
                                        }
                                    }
                                    Ok(Message::Ping(_)) => {
                                        // tungstenite 已自动排队 Pong，限时刷出即可；超时或底层写错均立即重连。
                                        if !matches!(
                                            tokio::time::timeout(CONTROL_WRITE_TIMEOUT, ws.flush())
                                                .await,
                                            Ok(Ok(()))
                                        ) {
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
        tokio::time::sleep(backoff + jitter_ms(500)).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn bridge_and_enqueue(
    relay_url: String,
    conn_id: String,
    keypair: Arc<NoiseKeypair>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    tx: mpsc::Sender<Box<dyn Channel>>,
    unlock_tx: mpsc::Sender<String>,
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
        let cid_for_unlock = conn_id.clone();
        let on_unlock: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if unlock_tx.try_send(cid_for_unlock.clone()).is_err() {
                warn!(conn_id = %cid_for_unlock, "中继 unlock 通知队列已满，未能及时放行大帧");
            }
        });
        let raw: Box<dyn Channel> = Box::new(WsChannel::from_client_with_unlock(
            socket,
            format!("relay:{conn_id}"),
            budget,
            on_unlock,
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
