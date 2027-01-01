//! 中继已握手连接会话处理：Hub 控制通道（心跳 + `unlock` 放行）、Link 等待建桥与 `/bridge` 认领。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{HubCommand, RelayControlNotice, WS_WRITE_TIMEOUT, is_valid_relay_id};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tracing::{Instrument, debug, debug_span, info, warn};
use uuid::Uuid;

use super::{ActiveLink, HTTP_SHORT_REPLY_TIMEOUT, HubEntry, REQUEST_LINE_TIMEOUT, RelayState};
use crate::frame_gate::FrameQuotaHandle;
use crate::guard::{
    IpConnPermit, check_token, parse_raw_auth_headers, read_http_headers, reply_http_non_ws,
    resolve_client_ip_from_headers, wait_shutdown,
};
use crate::pipe::{WsStream, close_ws, pipe_bidirectional_gated};
use std::net::SocketAddr;
use tokio::net::TcpStream;

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// 允许连续错失 3 次 Pong（第 4 个心跳周期触发，约 80 秒）再判定失活，避免单次网络抖动误踢健康 Hub。
const MAX_MISSED_PONGS: u8 = 3;
pub(super) const HUB_NOTICE_QUEUE: usize = 64;
const MAX_PENDING_GLOBAL: usize = 256;
const MAX_PENDING_PER_HUB: usize = 32;

/// 只有限时内写入成功且未触发停机才保留在线状态；停机、写错或超时立即进入清理路径。
pub(super) async fn control_write<E>(
    write: impl Future<Output = Result<(), E>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown_rx) => false,
        res = tokio::time::timeout(WS_WRITE_TIMEOUT, write) => matches!(res, Ok(Ok(()))),
    }
}

/// 清理指定 Hub 代际下尚未建桥的孤儿 Link：立即释放未认证槽位并唤醒 `wait_for_bridge` 断开连接。
fn cancel_orphan_pending_links(
    links: &mut std::collections::HashMap<String, ActiveLink>,
    node_id: &str,
    hub_gen: u64,
) {
    links.retain(|_, link| {
        if link.node_id == node_id && link.hub_gen == hub_gen && link.waiter.is_some() {
            link.unauth.release();
            let _ = link.waiter.take();
            return false;
        }
        true
    });
}

/// `/hub` 与 `/bridge` 在占用专属 `hub_pre_handshake_slots` 前先完成 Origin 与口令预校验，
/// 防止未鉴权慢速请求打满专属预握手池阻断合法 Hub/Bridge。
pub(super) async fn pre_auth_hub_family(
    stream: &mut TcpStream,
    peer: SocketAddr,
    state: &RelayState,
    prefix: &mut Vec<u8>,
    handshake_deadline: Instant,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let auth_deadline = handshake_deadline.min(Instant::now() + REQUEST_LINE_TIMEOUT);
    let hdr_end = tokio::select! {
        biased;
        () = wait_shutdown(shutdown_rx) => return Err("中继正在关闭".to_owned()),
        res = read_http_headers(stream, prefix, auth_deadline) => res?,
    };
    let raw_hdrs = match parse_raw_auth_headers(&prefix[..hdr_end]) {
        Ok(h) => h,
        Err(reason) => {
            reply_http_non_ws(
                stream,
                prefix,
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                HTTP_SHORT_REPLY_TIMEOUT,
                handshake_deadline,
                shutdown_rx,
            )
            .await;
            return Err(reason.to_owned());
        }
    };
    let resp: &'static [u8] = if raw_hdrs.has_origin {
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    } else if state.token.is_some() {
        let client_ip = resolve_client_ip_from_headers(
            peer.ip(),
            &raw_hdrs.xff,
            &raw_hdrs.x_real_ip,
            &state.trusted_proxies,
            state.client_ip_header,
        );
        if state.ip_guard.is_auth_blocked(client_ip) {
            b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        } else if check_token(state.token.as_deref(), raw_hdrs.bearer).is_err() {
            state.ip_guard.record_auth_fail(client_ip);
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        } else {
            return Ok(());
        }
    } else {
        return Ok(());
    };
    reply_http_non_ws(
        stream,
        prefix,
        resp,
        HTTP_SHORT_REPLY_TIMEOUT,
        handshake_deadline,
        shutdown_rx,
    )
    .await;
    Err("Hub/Bridge 预校验未通过".to_owned())
}

pub(super) async fn handle_hub<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: String,
    incoming_slot: Option<OwnedSemaphorePermit>,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel(HUB_NOTICE_QUEUE);
    let owner = tx.downgrade();
    let (stop, replaced) = oneshot::channel();
    let generation = state.next_hub_gen.fetch_add(1, Ordering::Relaxed);
    let register_res: Result<Option<u64>, &'static str> = {
        let mut hubs = state.lock_hubs();
        let old = hubs.remove(&node_id);
        match (incoming_slot, old) {
            (Some(s), prev) => {
                let prev_gen = prev.map(|p| {
                    let _ = p.stop.send(());
                    p.generation
                });
                hubs.insert(
                    node_id.clone(),
                    HubEntry {
                        generation,
                        slot: s,
                        stop,
                        tx,
                    },
                );
                if let Some(old_gen) = prev_gen {
                    let mut links = state.lock_links();
                    cancel_orphan_pending_links(&mut links, &node_id, old_gen);
                }
                Ok(prev_gen)
            }
            (None, Some(prev)) => {
                let _ = prev.stop.send(());
                let prev_gen = prev.generation;
                hubs.insert(
                    node_id.clone(),
                    HubEntry {
                        generation,
                        slot: prev.slot,
                        stop,
                        tx,
                    },
                );
                let mut links = state.lock_links();
                cancel_orphan_pending_links(&mut links, &node_id, prev_gen);
                Ok(Some(prev_gen))
            }
            (None, None) => match Arc::clone(&state.hub_control_slots).try_acquire_owned() {
                Ok(s) => {
                    hubs.insert(
                        node_id.clone(),
                        HubEntry {
                            generation,
                            slot: s,
                            stop,
                            tx,
                        },
                    );
                    Ok(None)
                }
                Err(_) => Err("hub busy"),
            },
        }
    };
    let old_gen = match register_res {
        Ok(prev_gen) => prev_gen,
        Err(msg) => {
            close_ws(&mut ws, "hub").await;
            return Err(msg.to_owned());
        }
    };
    if let Some(prev_gen) = old_gen {
        warn!(%node_id, old_gen = prev_gen, new_gen = generation, "同 node_id 新 Hub 已替换旧控制连接");
    }
    info!(%node_id, "Hub 已接入中继");

    // 替换信号也能打断正在等待的控制写入，独立的数据桥不受影响。
    tokio::select! {
        biased;
        _ = replaced => return Ok(()),
        _ = hub_control(ws, &node_id, generation, &state, rx) => {}
    }
    cleanup_hub_on_exit(&state, &node_id, generation, owner);
    Ok(())
}

fn cleanup_hub_on_exit(
    state: &RelayState,
    node_id: &str,
    generation: u64,
    owner: mpsc::WeakSender<String>,
) {
    let mut hubs = state.lock_hubs();
    if let Some(owner) = owner.upgrade()
        && hubs
            .get(node_id)
            .is_some_and(|entry| owner.same_channel(&entry.tx))
    {
        hubs.remove(node_id);
        let mut links = state.lock_links();
        cancel_orphan_pending_links(&mut links, node_id, generation);
        info!(%node_id, "Hub 已断开中继");
    }
}

pub(super) async fn hub_control<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: &str,
    generation: u64,
    state: &RelayState,
    mut rx: mpsc::Receiver<String>,
) {
    let mut shutdown_rx = state.shutdown.subscribe();
    let mut ticker = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut missed_pongs: u8 = 0;
    loop {
        if *shutdown_rx.borrow_and_update() {
            close_ws(&mut ws, "hub").await;
            break;
        }
        // 仅保留停机信号高优检查；避免持续 `/link` Accept 通知通过 `biased;` 饿死 `Unlock` 与心跳检测。
        tokio::select! {
            () = wait_shutdown(&mut shutdown_rx) => {
                close_ws(&mut ws, "hub").await;
                break;
            }
            maybe_notice = rx.recv() => {
                let Some(text) = maybe_notice else { break; };
                if !control_write(ws.send(Message::Text(text.into())), &mut shutdown_rx).await {
                    break;
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Ping(_))) => {
                        missed_pongs = 0;
                        if !control_write(ws.flush(), &mut shutdown_rx).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => missed_pongs = 0,
                    Some(Ok(Message::Text(ref t))) => {
                        missed_pongs = 0;
                        if let Ok(HubCommand::Unlock { conn_id }) = serde_json::from_str(t) {
                            if !is_valid_relay_id(&conn_id) {
                                warn!(%node_id, conn_id_len = conn_id.len(), "忽略非法 unlock 连接编号");
                                continue;
                            }
                            let ok = {
                                // 严格按 hubs -> active_links 顺序加锁：仅允许当前活跃代际的 Hub 解锁已完成 /bridge 建桥
                                // 且所属代际不晚于自身的 Link（兼容控制连接切代时仍存活的已鉴权桥接，仍拦截旧代际越权解锁）。
                                let hubs = state.lock_hubs();
                                let links = state.lock_links();
                                if hubs
                                    .get(node_id)
                                    .is_some_and(|entry| entry.generation == generation)
                                    && let Some(active) = links.get(&conn_id)
                                    && active.node_id == node_id
                                    && generation >= active.hub_gen
                                    && active.waiter.is_none()
                                {
                                    active.budget.store(usize::MAX, Ordering::Release);
                                    active.unauth.release();
                                    true
                                } else {
                                    false
                                }
                            };
                            let ack = RelayControlNotice::UnlockAck { conn_id, ok };
                            let Ok(text) = serde_json::to_string(&ack) else { break; };
                            if !control_write(ws.send(Message::Text(text.into())), &mut shutdown_rx).await {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        missed_pongs = 0;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
            _ = ticker.tick() => {
                if missed_pongs >= MAX_MISSED_PONGS {
                    debug!(node_id = %node_id, missed_pongs, "Hub 控制连接连续 Pong 超时，强制踢出死连接");
                    break;
                }
                if !control_write(ws.send(Message::Ping(Vec::new().into())), &mut shutdown_rx).await {
                    break;
                }
                missed_pongs = missed_pongs.saturating_add(1);
            }
        }
    }
}

pub(super) async fn handle_link(
    mut link_ws: WsStream,
    link_gate: FrameQuotaHandle,
    link_budget: Arc<AtomicUsize>,
    ip_permit: IpConnPermit,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let conn_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let mut shutdown_rx = state.shutdown.subscribe();
    let result = async {
        let notice = serde_json::to_string(&RelayControlNotice::Accept {
            conn_id: conn_id.clone(),
        })
        .map_err(|e| format!("序列化通知失败: {e}"))?;
        // 严格按 hubs -> active_links 顺序加锁，原子绑定 Hub 代际、登记待建桥并投递通知。
        {
            let hubs = state.lock_hubs();
            let hub = hubs
                .get(&node_id)
                .ok_or_else(|| format!("目标 Hub 未在线: {node_id}"))?;
            let mut links = state.lock_links();
            let pending = links.values().filter(|entry| entry.waiter.is_some());
            if pending.clone().count() >= MAX_PENDING_GLOBAL
                || pending.filter(|entry| entry.node_id == node_id).count() >= MAX_PENDING_PER_HUB
            {
                return Err(format!("待建桥队列已满: {node_id}"));
            }
            let active = ActiveLink {
                node_id: node_id.clone(),
                hub_gen: hub.generation,
                waiter: Some(tx),
                budget: link_budget,
                unauth: ip_permit.unauth_lease(),
            };
            links.insert(conn_id.clone(), active);
            if hub.tx.try_send(notice).is_err() {
                links.remove(&conn_id);
                return Err(format!("Hub 控制通道拥塞或已关闭: {node_id}"));
            }
        }
        wait_for_bridge(&mut link_ws, &conn_id, rx, &mut shutdown_rx).await
    }
    .await;
    match result {
        Ok((hub_ws, hub_gate, _bridge_permit, early)) => {
            let started = Instant::now();
            let short_id = &conn_id[..conn_id.len().min(8)];
            info!(%node_id, conn = short_id, "中继桥接已建立");
            let end = pipe_bidirectional_gated(
                link_ws,
                hub_ws,
                early,
                state.inflight_quota.clone(),
                shutdown_rx,
                link_gate,
                hub_gate,
            )
            .instrument(debug_span!("中继桥接", %node_id, %conn_id))
            .await;
            state.lock_links().remove(&conn_id);
            info!(
                %node_id,
                conn = short_id,
                duration_s = started.elapsed().as_secs(),
                reason = end.reason,
                to_link = end.to_link,
                to_hub = end.to_hub,
                "中继桥接已结束"
            );
            Ok(())
        }
        Err(err) => {
            // 失败后立即移除待建桥占位，避免 close_ws 阻塞期间继续占满队列或接受迟到的 /bridge / unlock。
            state.lock_links().remove(&conn_id);
            close_ws(&mut link_ws, "link").await;
            Err(err)
        }
    }
}

pub(super) type BridgeWaiterPayload = (WsStream, FrameQuotaHandle, OwnedSemaphorePermit);

async fn wait_for_bridge(
    link_ws: &mut WsStream,
    conn_id: &str,
    mut rx: oneshot::Receiver<BridgeWaiterPayload>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<
    (
        WsStream,
        FrameQuotaHandle,
        OwnedSemaphorePermit,
        Vec<Message>,
    ),
    String,
> {
    let deadline = Instant::now() + BRIDGE_TIMEOUT;
    let mut early = Vec::new();
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown_rx) => return Err(format!("中继正在关闭: {conn_id}")),
            res = &mut rx => {
                let (ws, hub_gate, permit) = res.map_err(|_| format!("Hub 建桥取消: {conn_id}"))?;
                return Ok((ws, hub_gate, permit, early));
            }
            _ = sleep_until(deadline) => return Err(format!("等待 Hub 建桥超时: {conn_id}")),
            item = link_ws.next() => match item {
                Some(Ok(msg @ (Message::Binary(_) | Message::Text(_)))) if early.len() < 4 => early.push(msg),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                _ => return Err(format!("Link 提前断开或早到帧过多: {conn_id}")),
            }
        }
    }
}

pub(super) fn claim_bridge_waiter(
    state: &RelayState,
    conn_id: &str,
) -> Result<oneshot::Sender<BridgeWaiterPayload>, String> {
    let hubs = state.lock_hubs();
    let mut links = state.lock_links();
    let Some(link) = links.get_mut(conn_id) else {
        return Err(format!("桥接编号不存在或已过期: {conn_id}"));
    };
    if !hubs
        .get(&link.node_id)
        .is_some_and(|entry| entry.generation == link.hub_gen)
    {
        return Err(format!("桥接所属 Hub 代际已失效: {conn_id}"));
    }
    link.waiter
        .take()
        .ok_or_else(|| format!("桥接编号不存在或已过期: {conn_id}"))
}

pub(super) async fn handle_bridge(
    ws: WsStream,
    hub_gate: FrameQuotaHandle,
    conn_id: String,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) -> Result<(), String> {
    let tx = claim_bridge_waiter(&state, &conn_id)?;
    if tx.send((ws, hub_gate, permit)).is_err() {
        warn!(conn_id = %conn_id, "Link 在桥接完成前已断开");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tokio::time::{Duration, timeout};

    use super::super::{PreHandshakeLimits, RelayConfig, serve_inner};
    use crate::guard::ClientIpHeader;

    #[tokio::test]
    async fn slow_hub_headers_do_not_starve_health_request_line_slots() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let limits = PreHandshakeLimits {
            request_line: 2,
            hub: 2,
            link: 2,
        };
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(serve_inner(
            listener,
            RelayConfig::default(),
            ClientIpHeader::Peer,
            limits,
            async move {
                let _ = shutdown_rx.await;
            },
        ));

        // 发起 4 条（> request_line=2）已完成首行但卡在请求头的慢速 /hub 连接：
        // 它们必须归还 req_line_permit 并迁入 hub_pre_auth_slots，不得饿死 /health。
        let mut slow_hubs = Vec::new();
        for _ in 0..4 {
            let mut s = TcpStream::connect(addr).await.expect("connect slow hub");
            s.write_all(b"GET /hub?node_id=slow HTTP/1.1\r\nHost: localhost\r\n")
                .await
                .expect("write partial hub");
            slow_hubs.push(s);
        }
        // 等待首行被读取完毕后，并发发起 /health 仍必须秒回 200 OK。
        tokio::task::yield_now().await;
        let mut health = TcpStream::connect(addr).await.expect("connect health");
        health
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write health");
        let mut resp = Vec::new();
        timeout(Duration::from_secs(1), health.read_to_end(&mut resp))
            .await
            .expect("健康检查被慢 /hub 饿死")
            .expect("read health");
        assert!(
            String::from_utf8_lossy(&resp).ends_with("\r\n\r\nok"),
            "实际响应: {}",
            String::from_utf8_lossy(&resp)
        );

        // 重复 Authorization 头在预鉴权阶段即被 400 Bad Request 拒绝。
        let mut dup = TcpStream::connect(addr).await.expect("connect dup auth");
        dup.write_all(
            b"GET /hub?node_id=dup HTTP/1.1\r\nHost: localhost\r\n\
              Authorization: Bearer a\r\nAuthorization: Bearer b\r\n\r\n",
        )
        .await
        .expect("write dup auth");
        let mut dup_resp = Vec::new();
        timeout(Duration::from_secs(1), dup.read_to_end(&mut dup_resp))
            .await
            .expect("dup auth timeout")
            .expect("read dup resp");
        assert!(
            dup_resp.starts_with(b"HTTP/1.1 400"),
            "重复 Authorization 必须返回 400，实际: {}",
            String::from_utf8_lossy(&dup_resp)
        );

        drop(slow_hubs);
        let _ = shutdown_tx.send(());
        let _ = timeout(Duration::from_secs(2), server).await;
    }
}

#[cfg(test)]
#[path = "relay_handlers_tests.rs"]
mod fair_tests;
