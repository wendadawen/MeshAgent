//! Hub 侧 WSS 中继监听器。
//!
//! 主动维持到中继 `/hub` 的控制长连接（显式 `rustls` TLS + 16 KiB 紧凑帧上限），
//! 收到新 Link 接入通知后校验 `conn_id` 并按需打开 `/bridge` 完成 Noise XX 握手，
//! 建链期间读流量封顶在 64 KiB；仅当网关层完成 244-bit Link 鉴权后，才经由已认证的 `/hub`
//! 控制通道向中继发送 `{"type":"unlock","conn_id":"..."}` 并等待中继确认放开大帧限额。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::shared::{
    HubCommand, RelayControlNotice, control_ws_config, is_valid_relay_id, jitter_backoff, ws_config,
};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel, connect_client_ws};

use super::{
    build_relay_request, sanitize_relay_url_for_pairing, validate_node_id, validate_relay_url,
};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const UNLOCK_QUEUE_CAPACITY: usize = 256;
const MAX_PENDING_UNLOCKS: usize = 256;
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(8);
/// 控制通道回复 `Pong` 刷出超时（严格短于 `UNLOCK_TIMEOUT`，兼顾热点/上行拥塞抗抖与在途 Link 鉴权不超时）。
const CONTROL_PONG_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_INFLIGHT_BRIDGES: usize = 64;
/// 单条 `/bridge` 建桥 + Noise XX 握手合并总超时，防止半开建桥长期占槽。
const BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
/// 控制连接至少稳定存活此时长后才重置退避，防止被秒踢时以 1 次/秒高频自旋。
const MIN_HEALTHY_DURATION: Duration = Duration::from_secs(30);

type ActiveUnlockSlot = watch::Receiver<Option<mpsc::Sender<UnlockRequest>>>;

struct UnlockRequest {
    conn_id: String,
    ack: oneshot::Sender<bool>,
}

/// 单飞管理在途大帧放行回执：同一 `conn_id` 并发请求合并等待同一回执，避免伪报拒绝。
#[derive(Default)]
struct PendingUnlocks {
    waiters: HashMap<String, Vec<oneshot::Sender<bool>>>,
}

impl PendingUnlocks {
    /// 返回 `true` 表示需要向中继发送新的 `unlock` 指令；`false` 表示已合并或已拒绝。
    fn register(&mut self, conn_id: &str, ack: oneshot::Sender<bool>) -> bool {
        if ack.is_closed() {
            return false;
        }
        // 清除已超时或取消的等待者，避免未返回回执的中继耗尽名额。
        self.waiters.retain(|_, list| {
            list.retain(|w| !w.is_closed());
            !list.is_empty()
        });
        if let Some(list) = self.waiters.get_mut(conn_id) {
            list.push(ack);
            return false;
        }
        if self.waiters.len() >= MAX_PENDING_UNLOCKS {
            let _ = ack.send(false);
            return false;
        }
        self.waiters.insert(conn_id.to_owned(), vec![ack]);
        true
    }

    fn resolve(&mut self, conn_id: &str, ok: bool) {
        if let Some(list) = self.waiters.remove(conn_id) {
            for ack in list {
                let _ = ack.send(ok);
            }
        }
    }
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
        Self::connect_inner(relay_url, node_id, keypair, None, None)
    }

    /// 带本机网络变更唤醒通道启动中继监听：网卡切换时立即打断半开控制连接与退避等待并重连。
    pub fn connect_with_wake(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
        wake_rx: Option<watch::Receiver<u64>>,
    ) -> Result<Self, TransportError> {
        Self::connect_inner(relay_url, node_id, keypair, None, wake_rx)
    }

    #[cfg(test)]
    pub(super) fn connect_with_tls(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
        tls_cfg: Arc<rustls::ClientConfig>,
    ) -> Result<Self, TransportError> {
        Self::connect_inner(relay_url, node_id, keypair, Some(tls_cfg), None)
    }

    fn connect_inner(
        relay_url: &str,
        node_id: String,
        keypair: Arc<NoiseKeypair>,
        tls_cfg: Option<Arc<rustls::ClientConfig>>,
        wake_rx: Option<watch::Receiver<u64>>,
    ) -> Result<Self, TransportError> {
        let normalized = validate_relay_url(relay_url)?;
        validate_node_id(&node_id)?;
        let display_addr = sanitize_relay_url_for_pairing(&normalized);
        let (tx, rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let task = tokio::spawn(hub_control_loop(
            normalized, node_id, keypair, tls_cfg, wake_rx, tx,
        ));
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
    is_valid_relay_id(id)
}

async fn flush_control_pong<S: SinkExt<Message> + Unpin>(ws: &mut S, budget: Duration) -> bool {
    matches!(tokio::time::timeout(budget, ws.flush()).await, Ok(Ok(())))
}

async fn wait_net_wake(wake_rx: &mut Option<watch::Receiver<u64>>) {
    match wake_rx.as_mut() {
        Some(rx) => {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            let _ = rx.borrow_and_update();
        }
        None => std::future::pending::<()>().await,
    }
}

async fn hub_control_loop(
    relay_url: String,
    node_id: String,
    keypair: Arc<NoiseKeypair>,
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    mut wake_rx: Option<watch::Receiver<u64>>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_BRIDGES));
    // 托管所有在途建桥任务，避免控制连接抖动误杀健康建桥，且监听器释放时统一取消无泄漏。
    let mut bridges = tokio::task::JoinSet::new();
    let (unlock_slot_tx, unlock_slot_rx) =
        watch::channel::<Option<mpsc::Sender<UnlockRequest>>>(None);
    let mut backoff = INITIAL_BACKOFF;
    let mut connect_failures = 0u32;
    let mut last_connect_err: Option<String> = None;
    let relay_label = sanitize_relay_url_for_pairing(&relay_url);

    loop {
        if tx.is_closed() {
            break;
        }
        if let Some(rx) = wake_rx.as_mut() {
            let _ = rx.borrow_and_update();
        }
        let hub_req = match build_relay_request(&relay_url, "hub", "node_id", &node_id) {
            Ok(req) => req,
            Err(err) => {
                warn!(error = %err, "构造中继控制请求失败，停止监听");
                return;
            }
        };
        let connected = tokio::select! {
            biased;
            _ = tx.closed() => break,
            _ = wait_net_wake(&mut wake_rx) => {
                backoff = INITIAL_BACKOFF;
                info!(relay = %relay_label, "建连期间检测到本机网络变化，立即重拨 WSS 中继");
                continue;
            }
            res = connect_client_ws(
                hub_req,
                control_ws_config(),
                tls_cfg.clone(),
                usize::MAX,
                true,
                &relay_label,
            ) => res,
        };
        let connected_at = Instant::now();
        match connected {
            Ok((mut ws, _budget)) => {
                connect_failures = 0;
                last_connect_err = None;
                info!(relay = %relay_label, "已连接 WSS 中继");

                const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(65);
                // 只有中继入站帧能证明连接存活，本地放行请求不续期。
                let mut read_deadline = Instant::now() + CONTROL_READ_TIMEOUT;
                // 队列和回执只属于本次控制连接；共享槽指向当前活跃代际，使控制连接切代后在途建桥仍可放行。
                let (unlock_tx, mut unlock_rx) =
                    mpsc::channel::<UnlockRequest>(UNLOCK_QUEUE_CAPACITY);
                unlock_slot_tx.send_replace(Some(unlock_tx));
                let mut pending = PendingUnlocks::default();
                let disconnect_reason = loop {
                    tokio::select! {
                        _ = tx.closed() => return,
                        _ = wait_net_wake(&mut wake_rx) => {
                            break "network_changed";
                        }
                        Some(_) = bridges.join_next(), if !bridges.is_empty() => {}
                        _ = sleep_until(read_deadline) => {
                            break "read_timeout";
                        }
                        Some(UnlockRequest { conn_id, ack }) = unlock_rx.recv() => {
                            if !pending.register(&conn_id, ack) {
                                continue;
                            }
                            let Ok(text) = serde_json::to_string(&HubCommand::Unlock { conn_id }) else {
                                break "unlock_encode_error";
                            };
                            if !matches!(
                                timeout_at(read_deadline.min(Instant::now() + UNLOCK_TIMEOUT), ws.send(Message::Text(text.into()))).await,
                                Ok(Ok(()))
                            ) {
                                break "unlock_write_failed";
                            }
                        }
                        item = ws.next() => {
                            let msg = match item {
                                Some(Ok(msg)) => msg,
                                Some(Err(err)) => {
                                    debug!(error = %err, "WSS 中继控制连接读错误");
                                    break "ws_read_error";
                                }
                                None => break "peer_eof",
                            };
                            read_deadline = Instant::now() + CONTROL_READ_TIMEOUT;
                            match msg {
                                Message::Text(text) => match serde_json::from_str::<RelayControlNotice>(&text) {
                                    Ok(RelayControlNotice::UnlockAck { conn_id, ok }) => {
                                        pending.resolve(&conn_id, ok);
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
                                        let u_slot = unlock_slot_rx.clone();
                                        bridges.spawn(async move {
                                            let _permit = permit;
                                            bridge_and_enqueue(relay, conn_id, kp, tls, tx, u_slot)
                                                .await;
                                        });
                                    }
                                    Err(_) => {}
                                },
                                Message::Ping(_) => {
                                    // tungstenite 已自动排队 Pong，限时刷出；超时或写错立即重连，避免阻塞 Accept/Unlock。
                                    if !flush_control_pong(&mut ws, CONTROL_PONG_TIMEOUT).await {
                                        break "pong_flush_timeout";
                                    }
                                }
                                Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                                Message::Close(_) => break "peer_close",
                            }
                        }
                    }
                };
                warn!(
                    relay = %relay_label,
                    reason = disconnect_reason,
                    uptime_s = connected_at.elapsed().as_secs(),
                    "WSS 中继控制连接已断开，准备重连"
                );
                unlock_slot_tx.send_replace(None);
                if disconnect_reason == "network_changed" {
                    backoff = INITIAL_BACKOFF;
                    continue;
                }
                if connected_at.elapsed() >= MIN_HEALTHY_DURATION {
                    backoff = INITIAL_BACKOFF;
                }
            }
            Err(err) => {
                connect_failures = connect_failures.saturating_add(1);
                let err_text = err.to_string();
                let should_warn = connect_failures == 1
                    || last_connect_err.as_deref() != Some(err_text.as_str())
                    || connect_failures.is_multiple_of(5);
                last_connect_err = Some(err_text);
                if should_warn {
                    warn!(
                        relay = %relay_label,
                        error = %err,
                        failures = connect_failures,
                        retry_secs = backoff.as_secs(),
                        "连接 WSS 中继失败，稍后重试"
                    );
                } else {
                    debug!(
                        relay = %relay_label,
                        error = %err,
                        failures = connect_failures,
                        retry_secs = backoff.as_secs(),
                        "连接 WSS 中继失败，稍后重试"
                    );
                }
            }
        }
        if tx.is_closed() {
            break;
        }
        tokio::select! {
            biased;
            _ = tx.closed() => break,
            _ = wait_net_wake(&mut wake_rx) => {
                backoff = INITIAL_BACKOFF;
                info!(relay = %relay_label, "检测到本机网络变化，跳过退避立即重连 WSS 中继");
            }
            _ = sleep_until(Instant::now() + jitter_backoff(backoff, MAX_BACKOFF)) => {
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
            }
        }
    }
}

async fn request_unlock(slot: ActiveUnlockSlot, conn_id: String) -> Result<(), TransportError> {
    // 始终取当前活跃控制代际（控制连接切代后在途建桥可直接复用新代际）；若当前无活跃控制通道或等待中途断开，立即唤醒报错。
    let tx = slot
        .borrow()
        .clone()
        .ok_or_else(|| TransportError::Io("中继控制通道已断开，无法投递放行请求".into()))?;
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
    unlock_slot: ActiveUnlockSlot,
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
                Box::pin(request_unlock(unlock_slot.clone(), conn_id.clone()))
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
    async fn full_unlock_queue_waits_for_capacity_and_control_rotation_recovers() {
        let (tx, mut rx) = mpsc::channel(1);
        let (slot_tx, slot_rx) = watch::channel(Some(tx.clone()));
        let permit = tx.reserve().await.expect("占满队列");
        let request = request_unlock(slot_rx.clone(), "等待空位".into());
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

        // 控制通道已完成切代后发起的 unlock 自动命中新代际，不因旧通道释放误杀。
        drop(rx);
        let (tx2, mut rx2) = mpsc::channel(1);
        slot_tx.send_replace(Some(tx2));
        let req2 = request_unlock(slot_rx.clone(), "切代放行".into());
        let rotated = async move {
            let next = rx2.recv().await.expect("新通道应收到放行请求");
            assert_eq!(next.conn_id, "切代放行");
            next.ack.send(true).expect("确认放行");
        };
        let (res2, _) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(req2, rotated)
        })
        .await
        .expect("控制连接切代后未能在限时内放行");
        res2.expect("控制连接切代后应放行成功");

        // 控制通道断开时应立即报错退出，不得干等超时。
        slot_tx.send_replace(None);
        assert!(matches!(
            request_unlock(slot_rx, "通道已断".into()).await,
            Err(TransportError::Io(_))
        ));
    }

    #[test]
    fn pending_unlocks_coalesces_concurrent_requests_for_same_conn() {
        let mut pending = PendingUnlocks::default();
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        assert!(pending.register("cid-same", tx1), "首次请求应触发外发");
        assert!(
            !pending.register("cid-same", tx2),
            "同连接并发请求应单飞合并，不得重复外发或立即失败"
        );
        assert!(rx2.try_recv().is_err(), "合并等待者不应被提前伪报拒绝");

        pending.resolve("cid-same", true);
        assert_eq!(rx1.try_recv(), Ok(true));
        assert_eq!(rx2.try_recv(), Ok(true));
    }

    #[tokio::test]
    async fn control_pong_flush_times_out_well_before_unlock_timeout() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct StalledFlushSink;
        impl futures_util::Sink<Message> for StalledFlushSink {
            type Error = std::io::Error;
            fn poll_ready(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
                Ok(())
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }
            fn poll_close(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }

        assert!(CONTROL_PONG_TIMEOUT <= Duration::from_secs(4));
        assert!(CONTROL_PONG_TIMEOUT < UNLOCK_TIMEOUT);

        let mut stalled = StalledFlushSink;
        let started = Instant::now();
        let ok = flush_control_pong(&mut stalled, Duration::from_millis(60)).await;
        assert!(!ok, "卡住的 Pong 刷出必须在超时后返回 false 触发重连");
        assert!(started.elapsed() < Duration::from_secs(1));

        let mut healthy = Box::pin(futures_util::sink::unfold((), |(), _: Message| {
            std::future::ready(Ok::<(), std::io::Error>(()))
        }));
        assert!(flush_control_pong(&mut healthy, CONTROL_PONG_TIMEOUT).await);
    }
}
