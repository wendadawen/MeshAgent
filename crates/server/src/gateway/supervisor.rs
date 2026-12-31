//! 局域网监听接入循环、本机网卡变更监测与 WSS 盲转中继动态监督器。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{
    Listener, NoiseKeypair, TransportError, WssListener, detect_lan_addrs, filter_remote_lan_addrs,
};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};

use super::{AppState, stream};

const NET_WATCH_INTERVAL: Duration = Duration::from_secs(3);

/// 若监听在通配地址（`0.0.0.0:port` / `[::]:port`），本机服务发现写入 `127.0.0.1:port` 兼容 Windows 与 macOS。
pub(super) fn local_connect_addr(listen_addr: &str) -> String {
    match listen_addr.parse::<SocketAddr>() {
        Ok(sock) if sock.ip().is_unspecified() => format!("127.0.0.1:{}", sock.port()),
        _ => listen_addr.to_owned(),
    }
}

fn network_fingerprint(addrs: &[String]) -> (Option<String>, Vec<String>) {
    let primary = addrs.first().cloned();
    let mut sorted = addrs.to_vec();
    sorted.sort();
    (primary, sorted)
}

/// 定时零发包监测宿主机活跃非回环网卡变化：Wi-Fi/热点切换时更新局域网地址快照并唤醒中继秒重连。
pub(super) fn spawn_network_watcher(
    listen_addr: String,
    state: Arc<AppState>,
    mut stop_rx: watch::Receiver<bool>,
) -> (JoinHandle<()>, watch::Receiver<u64>) {
    let (wake_tx, wake_rx) = watch::channel(0u64);
    let is_loopback = listen_addr
        .parse::<SocketAddr>()
        .is_ok_and(|sock| sock.ip().is_loopback());
    let handle = tokio::spawn(async move {
        if is_loopback {
            let _ = stop_rx.wait_for(|flag| *flag).await;
            return;
        }
        let initial = filter_remote_lan_addrs(detect_lan_addrs(&listen_addr));
        let mut prev = network_fingerprint(&initial);
        let mut ticker = interval(NET_WATCH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.wait_for(|flag| *flag) => break,
                _ = ticker.tick() => {
                    let live = filter_remote_lan_addrs(detect_lan_addrs(&listen_addr));
                    let next = network_fingerprint(&live);
                    if next != prev {
                        tracing::info!(
                            lan_addrs = ?live,
                            "检测到宿主机局域网网卡变化，刷新地址快照并触发 WSS 中继即时重连"
                        );
                        prev = next;
                        state.lan_addrs.update(live);
                        wake_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                    }
                }
            }
        }
    });
    (handle, wake_rx)
}

/// 监听 Hub 设置中的 `relay_url` 变更，按需启停、指数退避重试或重建 WSS 中继监听。
pub(super) async fn relay_supervisor(
    mut relay_rx: watch::Receiver<Option<String>>,
    node_id: String,
    keypair: NoiseKeypair,
    state: Arc<AppState>,
    mut net_wake_rx: watch::Receiver<u64>,
    mut stop_rx: watch::Receiver<bool>,
) {
    const MAX_BACKOFF_SECS: u64 = 30;
    let mut backoff_secs: u64 = 1;
    let mut last_url: Option<String> = None;
    loop {
        if *stop_rx.borrow() {
            break;
        }
        let current_url = relay_rx.borrow_and_update().clone();
        if current_url != last_url {
            last_url = current_url.clone();
            backoff_secs = 1;
        }
        let Some(url) = current_url else {
            tokio::select! {
                _ = stop_rx.changed() => break,
                res = relay_rx.changed() => if res.is_err() { break; },
            }
            continue;
        };

        let _ = net_wake_rx.borrow_and_update();
        let listener = match WssListener::connect_with_wake(
            &url,
            node_id.clone(),
            Arc::new(keypair.clone()),
            Some(net_wake_rx.clone()),
        ) {
            Ok(l) => l,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    retry_secs = backoff_secs,
                    "启动 WSS 中继监听失败，稍后指数退避重试"
                );
                let delay = Duration::from_secs(backoff_secs);
                backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF_SECS);
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = relay_rx.changed() => if res.is_err() { break; },
                    Ok(()) = net_wake_rx.changed() => {
                        backoff_secs = 1;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };

        let (relay_conn_cancel_tx, relay_conn_cancel_rx) = watch::channel(false);
        let mut closed_unexpectedly = false;
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    let _ = relay_conn_cancel_tx.send(true);
                    return;
                }
                res = relay_rx.changed() => {
                    // 热改或清空 relay_url 时，立即向经由旧 WssListener 建立的所有 /bridge 连接广播取消。
                    let _ = relay_conn_cancel_tx.send(true);
                    if res.is_err() {
                        return;
                    }
                    break;
                }
                open = accept_next(&listener, &state, Some(&relay_conn_cancel_rx)) => {
                    if !open {
                        closed_unexpectedly = true;
                        break;
                    }
                    backoff_secs = 1;
                }
            }
        }
        let _ = relay_conn_cancel_tx.send(true);
        if closed_unexpectedly {
            let delay = Duration::from_secs(backoff_secs);
            backoff_secs = (backoff_secs * 2).min(MAX_BACKOFF_SECS);
            tracing::warn!(
                retry_secs = delay.as_secs(),
                "WSS 中继监听通道已关闭，稍后重建"
            );
            tokio::select! {
                _ = stop_rx.changed() => break,
                res = relay_rx.changed() => if res.is_err() { break; },
                Ok(()) = net_wake_rx.changed() => {
                    backoff_secs = 1;
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
}

pub(super) async fn accept_loop(
    listener: &dyn Listener,
    shutdown: oneshot::Receiver<()>,
    state: Arc<AppState>,
) {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.as_mut() => break,
            open = accept_next(listener, &state, None) => if !open { break; },
        }
    }
}

/// 两种监听共用接入与退避逻辑；停机或切换中继可随时取消正在等待的重试与已建连接。
async fn accept_next(
    listener: &dyn Listener,
    state: &Arc<AppState>,
    extra_cancel: Option<&watch::Receiver<bool>>,
) -> bool {
    let mut delay = Duration::from_millis(50);
    loop {
        match listener.accept().await {
            Ok(channel) => {
                tokio::spawn(stream::handle_connection_with_cancel(
                    channel,
                    Arc::clone(state),
                    extra_cancel.cloned(),
                ));
                return true;
            }
            Err(TransportError::Closed) => return false,
            Err(err) => {
                tracing::warn!("接入暂遇错误，稍后重试: {err}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::network_fingerprint;

    #[test]
    fn network_fingerprint_detects_ip_switch_and_primary_route_change() {
        let a = network_fingerprint(&[
            "192.168.0.101:39771".to_owned(),
            "10.0.0.2:39771".to_owned(),
        ]);
        let b = network_fingerprint(&[
            "192.168.145.43:39771".to_owned(),
            "10.0.0.2:39771".to_owned(),
        ]);
        let c = network_fingerprint(&[
            "10.0.0.2:39771".to_owned(),
            "192.168.0.101:39771".to_owned(),
        ]);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a,
            network_fingerprint(&[
                "192.168.0.101:39771".to_owned(),
                "10.0.0.2:39771".to_owned(),
            ])
        );
    }
}
