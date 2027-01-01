//! 局域网监听接入循环、本机网卡变更监测与 WSS 盲转中继动态监督器。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use mesh_transport::{
    Listener, NoiseKeypair, TransportError, WssListener, detect_lan_addrs, filter_remote_lan_addrs,
};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval};

use super::{AppState, stream};

const NET_WATCH_INTERVAL: Duration = Duration::from_secs(3);
/// 宿主机休眠唤醒检测阈值：壁钟相对单调时钟跳变超过 10s 即视为发生休眠，唤醒中继秒重连。
const SLEEP_WAKE_THRESHOLD: Duration = Duration::from_secs(10);
/// 网卡连续空快照达到 3 个周期（9s）后才视作真实断网，避免 Wi-Fi 瞬断抖动误踢健康连接。
const OUTAGE_EMPTY_TICKS: u32 = 3;
/// 若监听在通配地址（`0.0.0.0:port` / `[::]:port`），本机服务发现写入同族回环地址。
pub(super) fn local_connect_addr(listen_addr: &str) -> String {
    match listen_addr.parse::<SocketAddr>() {
        Ok(SocketAddr::V4(v4)) if v4.ip().is_unspecified() => format!("127.0.0.1:{}", v4.port()),
        Ok(SocketAddr::V6(v6)) if v6.ip().is_unspecified() => format!("[::1]:{}", v6.port()),
        _ => listen_addr.to_owned(),
    }
}

fn is_wall_clock_resumed(
    last: (SystemTime, Instant),
    now: (SystemTime, Instant),
    threshold: Duration,
) -> bool {
    now.0
        .duration_since(last.0)
        .is_ok_and(|wall| wall.saturating_sub(now.1.duration_since(last.1)) > threshold)
}

fn network_fingerprint(addrs: &[String]) -> (Option<String>, Vec<String>) {
    let primary = addrs.first().cloned();
    let mut sorted = addrs.to_vec();
    sorted.sort();
    (primary, sorted)
}

fn should_redial(changed: bool, recovered: bool, pending_wake: &mut bool) -> bool {
    std::mem::take(pending_wake) || changed || recovered
}

/// 定时零发包监测宿主机活跃非回环网卡变化与休眠唤醒：
/// 即使监听在 `127.0.0.1` 也持续监测宿主机切网/休眠以唤醒中继重连，但不污染非回环局域网快照。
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
        let probe_addr = if is_loopback {
            "0.0.0.0:1"
        } else {
            listen_addr.as_str()
        };
        let initial = if is_loopback {
            filter_remote_lan_addrs(detect_lan_addrs(probe_addr))
        } else {
            state.lan_addrs.current().1
        };
        let mut prev = network_fingerprint(&initial);
        let mut last_tick = (SystemTime::now(), Instant::now());
        let mut empty_ticks = 0u32;
        let mut pending_wake = false;
        let mut ticker = interval(NET_WATCH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.wait_for(|flag| *flag) => break,
                _ = ticker.tick() => {
                    let now = (SystemTime::now(), Instant::now());
                    if is_wall_clock_resumed(last_tick, now, SLEEP_WAKE_THRESHOLD) {
                        tracing::info!("检测到宿主机从休眠唤醒，准备刷新 WSS 中继连接");
                        pending_wake = true;
                    }
                    last_tick = now;
                    let live = filter_remote_lan_addrs(detect_lan_addrs(probe_addr));
                    if live.is_empty() {
                        empty_ticks = empty_ticks.saturating_add(1);
                        continue;
                    }
                    let next = network_fingerprint(&live);
                    let changed = next != prev;
                    let recovered = empty_ticks >= OUTAGE_EMPTY_TICKS;
                    empty_ticks = 0;
                    if changed {
                        prev = next;
                        if !is_loopback {
                            state.lan_addrs.update(live.clone());
                        }
                    }
                    if should_redial(changed,recovered,&mut pending_wake) {
                        tracing::info!(
                            lan_addrs = ?live,
                            changed,
                            recovered,
                            "宿主机网络变化或唤醒恢复，已刷新快照并触发 WSS 中继即时重连"
                        );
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
        drop(listener);
        if closed_unexpectedly {
            let _ = relay_conn_cancel_tx.send(true);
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
    use std::time::{Duration, SystemTime};
    use tokio::time::Instant;

    use super::{is_wall_clock_resumed, local_connect_addr, network_fingerprint};

    #[tokio::test]
    async fn relay_swap_drains_settings_reply_behind_event() {
        use crate::gateway::tests::*;
        use mesh_protocol::{ClientFrame, HubScope, Reply, RpcResult, ServerFrame};
        use std::sync::{Arc, atomic::Ordering};
        let (_dir, state) = test_app_state().await.unwrap();
        let (_, token) = pair_link(&state, "手机").await;
        let mut updates = state.settings.subscribe_relay();
        for url in ["wss://one.example", "wss://two.example", ""] {
            let gate = Arc::new(SendGate::default());
            let (ch, tx, mut rx) = TestChannel::pair(Some(gate.clone()), None);
            let (cancel, signal) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(super::stream::handle_connection_with_cancel(
                ch,
                state.clone(),
                Some(signal),
            ));
            tx.send(encode_hello(Some(token.clone()), None)).unwrap();
            assert!(matches!(
                next_frame(&mut rx).await,
                ServerFrame::Welcome { .. }
            ));
            gate.arm_next_event.store(true, Ordering::SeqCst);
            pub_hub(&state, HubScope::Links).await;
            within(gate.entered.notified()).await;
            let command = serde_json::from_value(
                serde_json::json!({"type":"update_hub_settings","relay_url":url}),
            )
            .unwrap();
            tx.send_and_wait_processed(
                serde_json::to_vec(&ClientFrame::Request { id: 1, command }).unwrap(),
            )
            .await;
            within(updates.changed()).await.unwrap();
            cancel.send(true).unwrap();
            tokio::task::yield_now().await;
            gate.release.notify_one();
            within(task).await.unwrap();
            let mut success = false;
            while let Ok(frame) = rx.try_recv() {
                if let ServerFrame::Response {
                    id: 1,
                    result: RpcResult::Ok(reply),
                } = frame
                {
                    let Reply::HubSettings(settings) = *reply else {
                        panic!("设置响应错误")
                    };
                    assert_eq!(settings.relay_url, *updates.borrow());
                    success = true;
                }
            }
            assert!(success, "中继切换前须写完设置响应");
        }
    }

    #[test]
    fn local_connect_addr_maps_unspecified_v4_and_v6_to_matching_loopback() {
        assert_eq!(local_connect_addr("0.0.0.0:39771"), "127.0.0.1:39771");
        assert_eq!(local_connect_addr("[::]:39771"), "[::1]:39771");
        assert_eq!(local_connect_addr("192.168.1.5:39771"), "192.168.1.5:39771");
    }

    #[test]
    fn wall_clock_resume_detects_sleep_jump_without_false_positive() {
        let wall = SystemTime::now();
        let mono = Instant::now();
        assert!(!is_wall_clock_resumed(
            (wall, mono),
            (wall + Duration::from_secs(3), mono + Duration::from_secs(3)),
            Duration::from_secs(10),
        ));
        assert!(is_wall_clock_resumed(
            (wall, mono),
            (
                wall + Duration::from_secs(60),
                mono + Duration::from_secs(3)
            ),
            Duration::from_secs(10),
        ));
    }

    #[test]
    fn wake_with_network_change_redials_only_once() {
        for (changed, recovered) in [(true, false), (false, true), (true, true), (false, false)] {
            let mut wake = true;
            assert!(super::should_redial(changed, recovered, &mut wake));
            assert!(!super::should_redial(false, false, &mut wake));
        }
    }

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
