//! 中继已握手连接会话处理：Hub 控制通道（心跳 + `unlock` 放行）、Link 等待建桥与 `/bridge` 认领。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::{HubCommand, RelayControlNotice, WS_WRITE_TIMEOUT};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tracing::{Instrument, debug, debug_span, info, warn};
use uuid::Uuid;

use super::{ActiveLink, HubEntry, RelayState, wait_shutdown};
use crate::guard::IpConnPermit;
use crate::pipe::{WsStream, close_ws, pipe_bidirectional_with_shutdown};

const BRIDGE_TIMEOUT: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// 允许连续错失 3 次 Pong（第 4 个心跳周期触发，约 80 秒）再判定失活，避免单次网络抖动误踢健康 Hub。
const MAX_MISSED_PONGS: u8 = 3;
pub(super) const HUB_NOTICE_QUEUE: usize = 64;
const MAX_PENDING_GLOBAL: usize = 256;
const MAX_PENDING_PER_HUB: usize = 32;

/// 只有限时内写入成功才保留在线状态；即时写错和超时都必须进入同一清理路径。
async fn control_write<E>(write: impl Future<Output = Result<(), E>>) -> bool {
    matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, write).await,
        Ok(Ok(()))
    )
}

pub(super) async fn handle_hub<S: AsyncRead + AsyncWrite + Unpin>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let (tx, rx) = mpsc::channel(HUB_NOTICE_QUEUE);
    let owner = tx.downgrade();
    let (stop, replaced) = oneshot::channel();
    if let Some(old) = state
        .hubs
        .lock()
        .await
        .insert(node_id.clone(), HubEntry { tx, stop })
    {
        let _ = old.stop.send(());
        warn!(%node_id, "同 node_id 新 Hub 已替换旧控制连接");
    }
    info!(%node_id, "Hub 已接入中继");

    // 替换信号也能打断正在等待的控制写入，独立的数据桥不受影响。
    tokio::select! {
        biased;
        _ = replaced => return Ok(()),
        _ = hub_control(ws, &node_id, &state, rx) => {}
    }
    let mut hubs = state.hubs.lock().await;
    if let Some(owner) = owner.upgrade()
        && hubs
            .get(&node_id)
            .is_some_and(|entry| owner.same_channel(&entry.tx))
    {
        hubs.remove(&node_id);
        info!(%node_id, "Hub 已断开中继");
    }
    Ok(())
}

async fn hub_control<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    node_id: &str,
    state: &RelayState,
    mut rx: mpsc::Receiver<String>,
) {
    let mut shutdown_rx = state.shutdown.subscribe();
    let mut ticker = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut missed_pongs: u8 = 0;
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown_rx) => {
                close_ws(&mut ws, "hub").await;
                break;
            }
            maybe_notice = rx.recv() => {
                let Some(text) = maybe_notice else { break; };
                if !control_write(ws.send(Message::Text(text.into()))).await {
                    break;
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Ping(_))) => {
                        missed_pongs = 0;
                        if !control_write(ws.flush()).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => missed_pongs = 0,
                    Some(Ok(Message::Text(ref t))) => {
                        missed_pongs = 0;
                        if let Ok(HubCommand::Unlock { conn_id }) = serde_json::from_str(t) {
                            let ok = {
                                let links = state.active_links.lock().await;
                                if let Some(active) = links.get(&conn_id)
                                    && active.node_id == node_id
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
                            if !control_write(ws.send(Message::Text(text.into()))).await {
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
                if !control_write(ws.send(Message::Ping(Vec::new().into()))).await {
                    break;
                }
                missed_pongs = missed_pongs.saturating_add(1);
            }
        }
    }
}

pub(super) async fn handle_link(
    mut link_ws: WsStream,
    link_budget: Arc<AtomicUsize>,
    ip_permit: IpConnPermit,
    node_id: String,
    state: Arc<RelayState>,
) -> Result<(), String> {
    let conn_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    let active = ActiveLink {
        node_id: node_id.clone(),
        waiter: Some(tx),
        budget: link_budget,
        unauth: ip_permit.unauth_lease(),
    };
    let mut shutdown_rx = state.shutdown.subscribe();
    let result = async {
        let notice = serde_json::to_string(&RelayControlNotice::Accept {
            conn_id: conn_id.clone(),
        })
        .map_err(|e| format!("序列化通知失败: {e}"))?;
        // 必须先登记再通知，避免早到的 unlock 丢失。建桥与放行共用同一条连接记录。
        {
            let mut links = state.active_links.lock().await;
            let pending = links.values().filter(|entry| entry.waiter.is_some());
            if pending.clone().count() >= MAX_PENDING_GLOBAL
                || pending.filter(|entry| entry.node_id == node_id).count() >= MAX_PENDING_PER_HUB
            {
                return Err(format!("待建桥队列已满: {node_id}"));
            }
            links.insert(conn_id.clone(), active);
        }
        {
            let hubs = state.hubs.lock().await;
            let hub = hubs
                .get(&node_id)
                .ok_or_else(|| format!("目标 Hub 未在线: {node_id}"))?;
            hub.tx
                .try_send(notice)
                .map_err(|_| format!("Hub 控制通道拥塞或已关闭: {node_id}"))?;
        }
        wait_for_bridge(&mut link_ws, &conn_id, rx, &mut shutdown_rx).await
    }
    .await;
    match result {
        Ok((hub_ws, _bridge_permit, early)) => {
            let started = Instant::now();
            let short_id = &conn_id[..conn_id.len().min(8)];
            info!(%node_id, conn = short_id, "中继桥接已建立");
            let end = pipe_bidirectional_with_shutdown(
                link_ws,
                hub_ws,
                early,
                state.inflight_quota.clone(),
                shutdown_rx,
            )
            .instrument(debug_span!("中继桥接", %node_id, %conn_id))
            .await;
            state.active_links.lock().await.remove(&conn_id);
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
            state.active_links.lock().await.remove(&conn_id);
            close_ws(&mut link_ws, "link").await;
            Err(err)
        }
    }
}

async fn wait_for_bridge(
    link_ws: &mut WsStream,
    conn_id: &str,
    mut rx: oneshot::Receiver<(WsStream, OwnedSemaphorePermit)>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(WsStream, OwnedSemaphorePermit, Vec<Message>), String> {
    let deadline = Instant::now() + BRIDGE_TIMEOUT;
    let mut early = Vec::new();
    loop {
        tokio::select! {
            biased;
            () = wait_shutdown(shutdown_rx) => return Err(format!("中继正在关闭: {conn_id}")),
            res = &mut rx => {
                let (ws, permit) = res.map_err(|_| format!("Hub 建桥取消: {conn_id}"))?;
                return Ok((ws, permit, early));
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

pub(super) async fn handle_bridge(
    ws: WsStream,
    conn_id: String,
    state: Arc<RelayState>,
    permit: OwnedSemaphorePermit,
) -> Result<(), String> {
    let waiter = state
        .active_links
        .lock()
        .await
        .get_mut(&conn_id)
        .and_then(|link| link.waiter.take());
    match waiter {
        Some(tx) => {
            if tx.send((ws, permit)).is_err() {
                warn!(conn_id = %conn_id, "Link 在桥接完成前已断开");
            }
            Ok(())
        }
        None => Err(format!("桥接编号不存在或已过期: {conn_id}")),
    }
}
