//! 局域网 WebSocket 接入监听器（支持 Noise XX 端到端加密、握手期读限额与浏览器 Origin 防护）。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::http::header::ORIGIN;

use crate::crypto::{NoiseKeypair, handshake_responder};
use crate::shared::{
    LimitedStream, accept_tcp, configure_tcp_keepalive, normalize_ip, unmap_ipv4, ws_config,
};
use crate::traits::{Channel, Listener, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel};

const ACCEPT_QUEUE_CAPACITY: usize = 64;
const MAX_INFLIGHT_HANDSHAKES: usize = 64;
/// 单非回环 IP 同时在途预认证握手上限（放宽至 16 以容忍 8 路重连风暴，同时防单机占满全部握手槽）。
const MAX_INFLIGHT_PER_IP: usize = 16;
/// 单非回环 IP 同时活跃连接总上限（鉴权后仍持续持有，防单机无界建连绕过单连接限额）。
const MAX_ACTIVE_PER_IP: usize = 32;
/// WS 升级 + Noise XX 握手的合并总超时，消除分段叠加拉长占槽时间。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);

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

fn try_enter_ip_limit(
    table: &Arc<StdMutex<HashMap<IpAddr, usize>>>,
    raw_ip: IpAddr,
    limit: usize,
) -> Result<Option<PerIpPermit>, ()> {
    // 回环地址豁免单 IP 限额（仍受全局 MAX_INFLIGHT_HANDSHAKES 约束），防止本机空 TCP 探活阻断合法 Link。
    if unmap_ipv4(raw_ip).is_loopback() {
        return Ok(None);
    }
    let ip = normalize_ip(raw_ip);
    let mut map = table.lock().map_err(|_| ())?;
    let entry = map.entry(ip).or_insert(0);
    if *entry >= limit {
        return Err(());
    }
    *entry += 1;
    Ok(Some(PerIpPermit {
        ip,
        table: Arc::clone(table),
    }))
}

/// 局域网 WebSocket 加密监听器（强制 Noise XX 端到端加密与预认证读限额）。
pub struct LanListener {
    local_addr: String,
    incoming: Mutex<mpsc::Receiver<Box<dyn Channel>>>,
    task: JoinHandle<()>,
}

impl LanListener {
    pub async fn bind(bind_addr: &str, keypair: Arc<NoiseKeypair>) -> Result<Self, TransportError> {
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
    keypair: Arc<NoiseKeypair>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    let handshakes = Arc::new(Semaphore::new(MAX_INFLIGHT_HANDSHAKES));
    let per_ip_preauth: Arc<StdMutex<HashMap<IpAddr, usize>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let per_ip_active: Arc<StdMutex<HashMap<IpAddr, usize>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    // 托管所有在途预认证握手任务，监听器释放或通道关闭时立即统一取消，消除 6s 残留。
    let mut tasks = JoinSet::new();
    loop {
        let accept = accept_tcp(&listener);
        tokio::pin!(accept);
        let (stream, peer) = loop {
            tokio::select! {
                biased;
                _ = tx.closed() => return,
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                pair = &mut accept => break pair,
            }
        };
        let Ok(preauth_permit) =
            try_enter_ip_limit(&per_ip_preauth, peer.ip(), MAX_INFLIGHT_PER_IP)
        else {
            tracing::warn!(%peer, "单 IP 局域网并发握手已达上限，已拒绝新连接");
            continue;
        };
        let Ok(active_permit) = try_enter_ip_limit(&per_ip_active, peer.ip(), MAX_ACTIVE_PER_IP)
        else {
            tracing::warn!(%peer, "单 IP 局域网活跃连接已达上限，已拒绝新连接");
            continue;
        };
        let Ok(permit) = Arc::clone(&handshakes).try_acquire_owned() else {
            tracing::warn!(%peer, "局域网并发握手已达上限，已拒绝新连接");
            continue;
        };
        let tx = tx.clone();
        let keypair = Arc::clone(&keypair);
        tasks.spawn(async move {
            let _permit = permit;
            upgrade_and_enqueue(
                stream,
                peer.to_string(),
                keypair,
                preauth_permit,
                active_permit,
                tx,
            )
            .await;
        });
    }
}

/// 单独协程完成 WebSocket 升级与 Noise XX 握手（共享统一总超时）；
/// 预认证名额在鉴权成功后经 `on_unlock` 释放，活跃连接名额随通道整个生命周期持有直至销毁。
async fn upgrade_and_enqueue(
    stream: TcpStream,
    peer: String,
    keypair: Arc<NoiseKeypair>,
    preauth_permit: Option<PerIpPermit>,
    active_permit: Option<PerIpPermit>,
    tx: mpsc::Sender<Box<dyn Channel>>,
) {
    configure_tcp_keepalive(&stream);
    let (limited, budget) = LimitedStream::new(stream, PRE_AUTH_READ_LIMIT);
    let held_preauth = StdMutex::new(preauth_permit);
    let result = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let socket = tokio_tungstenite::accept_hdr_async_with_config(
            crate::shared::DeferCloseStream::new(limited),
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

        let raw: Box<dyn Channel> = Box::new(WsChannel::new(
            socket,
            peer.clone(),
            budget,
            Some(Box::new(move || {
                // 仅释放预认证配额；active_permit 由闭包捕获直至通道销毁才归还。
                let _keep_active = &active_permit;
                if let Ok(mut guard) = held_preauth.lock() {
                    guard.take();
                }
                Box::pin(std::future::ready(Ok(())))
            })),
        ));
        handshake_responder(raw, &keypair)
            .await
            .map(|enc| Box::new(enc) as Box<dyn Channel>)
            .map_err(|err| format!("局域网 Noise 握手失败: {err}"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn loopback_exempt_and_non_loopback_enforces_preauth_and_active_caps() {
        let table = Arc::new(StdMutex::new(HashMap::new()));
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mapped_lo: IpAddr = "::ffff:127.0.0.1".parse().expect("mapped lo");
        let v6_lo: IpAddr = "::1".parse().expect("v6 lo");
        for ip in [loopback, mapped_lo, v6_lo] {
            for _ in 0..20 {
                assert!(
                    try_enter_ip_limit(&table, ip, MAX_INFLIGHT_PER_IP)
                        .expect("回环应豁免单 IP 上限")
                        .is_none()
                );
            }
        }

        let lan_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55));
        let mut held = Vec::new();
        for _ in 0..MAX_INFLIGHT_PER_IP {
            held.push(
                try_enter_ip_limit(&table, lan_ip, MAX_INFLIGHT_PER_IP)
                    .expect("限额内应允许")
                    .expect("非回环应持租约"),
            );
        }
        assert!(
            try_enter_ip_limit(&table, lan_ip, MAX_INFLIGHT_PER_IP).is_err(),
            "超过上限必须拒绝"
        );
        held.pop();
        assert!(try_enter_ip_limit(&table, lan_ip, MAX_INFLIGHT_PER_IP).is_ok());
    }

    #[tokio::test]
    async fn empty_loopback_tcp_connections_do_not_block_legitimate_local_link() {
        let kp = Arc::new(NoiseKeypair::generate().expect("kp"));
        let pub_key = kp.public_base64();
        let listener = LanListener::bind("127.0.0.1:0", kp).await.expect("bind");
        let addr = listener.local_addr();

        // 连续保持 6 条空回环 TCP 连接（远超旧上限 4），不得阻断合法本机 Link。
        let mut idle = Vec::new();
        for _ in 0..6 {
            idle.push(TcpStream::connect(&addr).await.expect("idle tcp"));
        }
        let url = format!("ws://{addr}/ws");
        let client_task =
            tokio::spawn(async move { crate::lan::connect_lan(&url, Some(&pub_key)).await });
        let server = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let client = tokio::time::timeout(Duration::from_secs(3), client_task)
            .await
            .expect("join")
            .expect("task ok")
            .expect("connect ok");
        client.send(b"ok".to_vec()).await.expect("send");
        let got = tokio::time::timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("recv timeout")
            .expect("recv ok");
        assert_eq!(got, Some(b"ok".to_vec()));
        drop(idle);
    }
}
