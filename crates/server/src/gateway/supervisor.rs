//! 局域网监听接入循环与 WSS 盲转中继动态监督器。

use std::sync::Arc;
use std::time::Duration;

use mesh_transport::{Listener, NoiseKeypair, TransportError, WssListener};
use tokio::sync::{oneshot, watch};

use super::{AppState, stream};

/// 若监听在通配地址（`0.0.0.0:port` / `[::]:port`），本机服务发现写入 `127.0.0.1:port` 兼容 Windows 与 macOS。
pub(super) fn local_connect_addr(listen_addr: &str) -> String {
    match listen_addr.parse::<std::net::SocketAddr>() {
        Ok(sock) if sock.ip().is_unspecified() => format!("127.0.0.1:{}", sock.port()),
        _ => listen_addr.to_owned(),
    }
}

/// 监听 Hub 设置中的 `relay_url` 变更，按需启停、指数退避重试或重建 WSS 中继监听。
pub(super) async fn relay_supervisor(
    mut relay_rx: watch::Receiver<Option<String>>,
    node_id: String,
    keypair: NoiseKeypair,
    state: Arc<AppState>,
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

        let listener = match WssListener::connect(&url, node_id.clone(), Arc::new(keypair.clone()))
        {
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
