//! 局域网 WebSocket 接入监听器（支持 Noise XX 端到端加密、握手期读限额与浏览器 Origin 防护）。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::ORIGIN;

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{LimitedStream, PRE_AUTH_READ_LIMIT, WsChannel, ws_config};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const MAX_INFLIGHT_HANDSHAKES: usize = 64;
/// 单 IP 同时在途预认证握手上限（防止局域网内单机占满全部握手槽）。
const MAX_INFLIGHT_PER_IP: usize = 4;
/// WS 升级 + Noise XX 握手的合并总超时，消除分段叠加拉长占槽时间。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return IpAddr::V4(mapped);
            }
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

struct PerIpPermit {
    ip: IpAddr,
    table: Arc<StdMutex<HashMap<IpAddr, usize>>>,
}

impl Drop for PerIpPermit {
    fn drop(&mut self) {
        let Ok(mut map) = self.table.lock() else {
            return;
        };
        if let Some(count) = map.get_mut(&self.ip) {
            if *count <= 1 {
                map.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

fn try_enter_ip(
    table: &Arc<StdMutex<HashMap<IpAddr, usize>>>,
    raw_ip: IpAddr,
) -> Option<PerIpPermit> {
    let ip = normalize_ip(raw_ip);
    let mut map = table.lock().ok()?;
    let entry = map.entry(ip).or_insert(0);
    if *entry >= MAX_INFLIGHT_PER_IP {
        return None;
    }
    *entry += 1;
    Some(PerIpPermit {
        ip,
        table: Arc::clone(table),
    })
}

pub(super) struct LanListener {
    local_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl LanListener {
    pub(super) async fn bind(
        bind_addr: &str,
        keypair: Option<Arc<NoiseKeypair>>,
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
    keypair: Option<Arc<NoiseKeypair>>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let handshakes = Arc::new(Semaphore::new(MAX_INFLIGHT_HANDSHAKES));
    let per_ip: Arc<StdMutex<HashMap<IpAddr, usize>>> = Arc::new(StdMutex::new(HashMap::new()));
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
        let Some(ip_permit) = try_enter_ip(&per_ip, peer.ip()) else {
            tracing::warn!(%peer, "单 IP 局域网并发握手已达上限，已拒绝新连接");
            continue;
        };
        let Ok(permit) = Arc::clone(&handshakes).try_acquire_owned() else {
            tracing::warn!(%peer, "局域网并发握手已达上限，已拒绝新连接");
            continue;
        };
        let tx = tx.clone();
        let keypair = keypair.clone();
        tokio::spawn(async move {
            let _permit = permit;
            upgrade_and_enqueue(stream, peer.to_string(), keypair, ip_permit, tx).await;
        });
    }
}

/// 单独协程完成 WebSocket 升级与 Noise XX 握手（共享统一总超时）；
/// 单 IP 未认证名额挂载到通道 `on_unlock`，直到 Hub 鉴权成功释放或通道关闭回收，防止单机刷空全局 `pre_hello_conns`。
async fn upgrade_and_enqueue(
    stream: TcpStream,
    peer: String,
    keypair: Option<Arc<NoiseKeypair>>,
    ip_permit: PerIpPermit,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let _ = stream.set_nodelay(true);
    let init_limit = if keypair.is_some() {
        PRE_AUTH_READ_LIMIT
    } else {
        usize::MAX
    };
    let (limited, budget) = LimitedStream::new(stream, init_limit);
    let peer_label = peer.clone();
    let held_ip = Arc::new(StdMutex::new(Some(ip_permit)));
    let on_unlock_slot = Arc::clone(&held_ip);
    let on_unlock: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Ok(mut guard) = on_unlock_slot.lock() {
            guard.take();
        }
    });
    let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, async move {
        let socket = tokio_tungstenite::accept_hdr_async_with_config(
            limited,
            |req: &Request, resp: Response| {
                // 原生客户端不发送浏览器 Origin 头；直接拦截以杜绝网页跨站 WebSocket 劫持/耗尽攻击。
                if req.headers().contains_key(ORIGIN) {
                    let mut err = ErrorResponse::new(Some("browser origin forbidden".into()));
                    *err.status_mut() = StatusCode::FORBIDDEN;
                    return Err(err);
                }
                Ok(resp)
            },
            Some(ws_config()),
        )
        .await
        .map_err(|err| format!("非 WebSocket 或被拒连接: {err}"))?;

        let raw: Box<dyn Channel> = Box::new(WsChannel::from_server_with_unlock(
            socket,
            peer_label.clone(),
            budget,
            on_unlock,
        ));
        match keypair {
            Some(kp) => handshake_responder(raw, &kp)
                .await
                .map(|enc| Box::new(enc) as Box<dyn Channel>)
                .map_err(|err| format!("局域网 Noise 握手失败: {err}")),
            None => Ok(raw),
        }
    })
    .await;

    match result {
        Ok(Ok(channel)) => {
            if tx.try_send(channel).is_err() {
                tracing::warn!(%peer, "局域网接入队列已满，已丢弃连接");
            }
        }
        Ok(Err(reason)) => {
            tracing::debug!(%peer, "{reason}，已丢弃连接");
        }
        Err(_) => {
            tracing::debug!(%peer, "局域网预认证握手总超时，已丢弃连接");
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
