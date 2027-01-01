//! 后台并行替代建连（唤醒竞速与中继→局域网探优回切）及平滑连接切换工具。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply, RpcResult, ServerFrame};
use mesh_transport::Dialer;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::traits::{ConnectionState, ConnectionVia, ConnectorError, HubConfig, NetworkMode};

use super::SessionEnd;
use super::io::{ConnIo, IncomingItem, Pending, reap_abandoned, settle_rpc_response};
use super::routes::{DialError, dial_route, race};
use super::session::{LiveView, handshake_conn_io};

/// 后台完成建连与 `Hello → Welcome` 握手后的就绪连接。
pub(super) struct ReadyConn {
    pub(super) continuation: Option<ReplacementTask>,
    pub(super) io: ConnIo,
    pub(super) view: LiveView,
    /// 若首次同步或 Hub 重建导致本地游标高于服务端最新序号，携带需对齐的目标序号。
    pub(super) aligned_last_seq: Option<u64>,
    /// 发起替代建连时观测到的 `hub_names` 修订号，防止切链期旧 `Welcome` 覆写期间完成的改名。
    pub(super) base_name_rev: Option<u64>,
}

/// 后台替代连接失败原因。
pub(super) enum ReplacementErr {
    /// 明确的硬拒绝（仅全路由竞速替换时传播；局域网探优不因陈旧内网节点杀掉健康中继）。
    Rejected(ErrorPayload),
    /// 瞬态失败或取消，静默丢弃并保持现有连接。
    Transient(String),
}

/// 直接由在线循环轮询，切网时丢弃候选即取消其拨号、发现和读写任务。
pub(super) struct ReplacementTask {
    pub(super) switchback: bool,
    future: std::pin::Pin<Box<dyn Future<Output = Result<ReadyConn, SessionEnd>> + Send>>,
}

#[derive(Clone)]
pub(super) struct ReplacementArgs {
    pub(super) dialer: Arc<dyn Dialer>,
    pub(super) config: HubConfig,
    pub(super) since_seq: Option<u64>,
    pub(super) timeout: Duration,
    pub(super) lan_head_start: Duration,
    pub(super) lan_only: bool,
    pub(super) prefer_relay: bool,
    pub(super) base_name_rev: Option<u64>,
}

pub(super) fn spawn_replacement(
    args: ReplacementArgs,
    cancel: watch::Receiver<bool>,
) -> ReplacementTask {
    ReplacementTask {
        switchback: args.lan_only,
        future: Box::pin(connect_candidate(args, cancel)),
    }
}

pub(super) async fn wait_replacement(
    slot: &mut Option<ReplacementTask>,
) -> Result<ReadyConn, ReplacementErr> {
    let Some(task) = slot.as_mut() else {
        return std::future::pending().await;
    };
    let res = task.future.as_mut().await;
    *slot = None;
    res.map_err(|end| match end {
        SessionEnd::Rejected(err) => ReplacementErr::Rejected(err),
        SessionEnd::Lost(msg) => ReplacementErr::Transient(msg),
        SessionEnd::Cancelled => ReplacementErr::Transient("已取消".into()),
    })
}

fn failure(err: DialError, mode: NetworkMode) -> SessionEnd {
    match err {
        DialError::NoEndpoints => {
            let reason = match mode {
                NetworkMode::RelayOnly => "仅中继模式未配置中继地址，请切回自动或配置中继",
                NetworkMode::LanOnly => "仅局域网模式没有可用地址，请切回自动或重新配对",
                NetworkMode::Auto => "没有可用的局域网或中继地址",
            };
            SessionEnd::Rejected(ErrorPayload::new(ErrorCode::InvalidInput, reason))
        }
        DialError::Cancelled => SessionEnd::Cancelled,
        DialError::KeyMismatch(detail) => {
            SessionEnd::Rejected(ErrorPayload::new(ErrorCode::HubKeyMismatch, detail))
        }
        DialError::Transient(msg) | DialError::Timeout(msg) => SessionEnd::Lost(msg),
    }
}

pub(super) async fn connect_candidate(
    args: ReplacementArgs,
    cancel: watch::Receiver<bool>,
) -> Result<ReadyConn, SessionEnd> {
    let mode = args.config.network_mode;
    let lan = route(args.clone(), ConnectionVia::Lan, cancel.clone());
    if args.lan_only {
        return lan.await.map_err(|e| failure(e, mode))?;
    }
    let (winner, late) = race(
        lan,
        route(args.clone(), ConnectionVia::Relay, cancel),
        args.timeout,
        args.lan_head_start,
        args.prefer_relay,
    )
    .await
    .map_err(|e| failure(e, mode))?;
    let mut ready = winner?;
    if let Some(late) = late {
        ready.continuation = Some(ReplacementTask {
            switchback: true,
            future: Box::pin(async move { late.await.map_err(|e| failure(e, mode))? }),
        });
    }
    Ok(ready)
}

async fn route(
    args: ReplacementArgs,
    via: ConnectionVia,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<Result<ReadyConn, SessionEnd>, DialError> {
    let (channel, via) = dial_route(
        &args.dialer,
        &args.config,
        via,
        args.timeout,
        Some(&cancel_rx),
    )
    .await?;
    let peer_lan_url = (via == crate::traits::ConnectionVia::Lan)
        .then(|| mesh_transport::normalize_remote_lan_ws_url(&channel.peer_label()))
        .flatten();
    let mut io = ConnIo::start(channel);
    match handshake_conn_io(
        &mut io,
        args.config.token,
        args.since_seq,
        via,
        args.timeout,
        &mut cancel_rx,
    )
    .await
    {
        Ok((mut view, aligned_last_seq, rtt_ms)) => {
            view.latency_ms = Some(rtt_ms);
            if let Some(url) = peer_lan_url
                && !view.lan_urls.contains(&url)
            {
                view.lan_urls.insert(0, url);
            }
            Ok(Ok(ReadyConn {
                continuation: None,
                io,
                view,
                aligned_last_seq,
                base_name_rev: args.base_name_rev,
            }))
        }
        Err(end) => {
            io.abort_tasks();
            match end {
                SessionEnd::Lost(msg) => Err(DialError::Transient(msg)),
                other => Ok(Err(other)),
            }
        }
    }
}

/// 半开旧连接被替代连接接管：立刻中止旧 IO 避免阻塞 1s close，并结算旧在途 RPC。
pub(super) fn retire_dead_conn(mut old_io: ConnIo, old_pending: Pending, hub_id: &str) {
    old_io.abort_tasks();
    for (_, waiter) in old_pending {
        let _ = waiter
            .reply_tx
            .send(Err(ConnectorError::Disconnected(hub_id.to_owned())));
    }
}

/// 排空旧健康连接所需的最小共享上下文，用于在旧连接返回 `Reply::HubSettings` 时同步最新 Hub 名称。
pub(super) struct DrainContext {
    pub(super) hub_names: Arc<StdMutex<HashMap<String, (u64, String)>>>,
    pub(super) active_gens: Arc<StdMutex<HashMap<String, u64>>>,
    pub(super) state_tx: watch::Sender<(ConnectionState, u64)>,
    pub(super) conn_gen: u64,
    /// 发起替代建连或切链前观测到的 `hub_names` 修订号，防止排空旧连接滞后响应回滚新名。
    pub(super) base_name_rev: Option<u64>,
    pub(super) hub_id: String,
}

/// 健康的旧连接被新连接接管：若无在途 RPC 立即后台优雅关闭；
/// 若仍有在途 RPC，则有界排空旧连接 `ServerFrame::Response` 并定期回收已超时放弃的等待者。
pub(super) fn spawn_drain_healthy_conn(
    drain_tasks: &mut JoinSet<()>,
    mut old_io: ConnIo,
    mut old_pending: Pending,
    ctx: DrainContext,
    drain_timeout: Duration,
) {
    reap_abandoned(&mut old_pending);
    if old_pending.is_empty() {
        drain_tasks.spawn(async move {
            old_io
                .shutdown(&SessionEnd::Cancelled, Pending::new(), &ctx.hub_id)
                .await;
        });
        return;
    }

    let mut base_name_rev = ctx.base_name_rev;

    drain_tasks.spawn(async move {
        let now = Instant::now();
        let deadline = now + drain_timeout;
        let reap_step = drain_timeout
            .min(Duration::from_millis(200))
            .max(Duration::from_millis(20));
        let mut reap_ticker = interval_at(now + reap_step, reap_step);
        reap_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        while !old_pending.is_empty() {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => break,
                _ = reap_ticker.tick() => {
                    reap_abandoned(&mut old_pending);
                }
                incoming = old_io.incoming.recv() => match incoming {
                    Some(Ok(IncomingItem { frame, .. })) => {
                        if let ServerFrame::Response { id, result } = *frame {
                            if let RpcResult::Ok(ref reply) = result
                                && let Reply::HubSettings(ref settings) = **reply
                            {
                                sync_drained_settings_name(
                                    &ctx,
                                    &settings.name,
                                    &mut base_name_rev,
                                );
                            }
                            settle_rpc_response(&mut old_pending, id, result);
                        }
                    }
                    Some(Err(_)) | None => break,
                },
            }
        }
        reap_abandoned(&mut old_pending);
        let end = if old_pending.is_empty() {
            SessionEnd::Cancelled
        } else {
            SessionEnd::Lost("旧连接排空超时".into())
        };
        old_io.shutdown(&end, old_pending, &ctx.hub_id).await;
    });
}

fn sync_drained_settings_name(ctx: &DrainContext, raw_name: &str, base_name_rev: &mut Option<u64>) {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return;
    }
    // 锁序严格固定为 `active_gens -> hub_names`，消除代际校验与名称写入间的 TOCTOU。
    let gens = ctx
        .active_gens
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if gens.get(&ctx.hub_id).copied() != Some(ctx.conn_gen) {
        return;
    }
    let mut names = ctx.hub_names.lock().unwrap_or_else(PoisonError::into_inner);
    // 切链后若新连接已完成改名推进修订号，排空旧连接滞后返回的 HubSettings 严禁铸造更高修订号回滚新名。
    if names.get(&ctx.hub_id).map(|(rev, _)| *rev) != *base_name_rev {
        return;
    }
    if names
        .get(&ctx.hub_id)
        .is_some_and(|(_, cur)| cur == trimmed)
    {
        return;
    }
    let rev = crate::store::next_name_rev();
    names.insert(ctx.hub_id.clone(), (rev, trimmed.to_owned()));
    *base_name_rev = Some(rev);
    drop(names);
    drop(gens);
    ctx.state_tx.send_modify(|(state, _)| {
        if let ConnectionState::Connected { server, .. } = state {
            server.name = trimmed.to_owned();
        }
    });
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;

#[cfg(test)]
mod cutover_tests {
    //! 切链同名称 `Welcome` 保留滞后改名、`connected_at` 重置与唤醒替换慢 RPC 排空回归测试。

    use std::sync::Arc;
    use std::time::Duration;

    use mesh_protocol::{
        ClientFrame, Command, HubSettings, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
        ServerInfo,
    };
    use tokio::time::timeout;

    use crate::conn::ConnTiming;
    use crate::conn::test_harness::{
        BOUND, DialStep, ScriptedDialer, TestConn, auto_config, connect_and_ack,
        empty_links_response, mock_pair, spawn_test_conn, submit_rpc, wait_state,
    };
    use crate::traits::{ConnectionState, ConnectionVia, NetworkMode};

    #[tokio::test(start_paused = true)]
    async fn switchback_same_welcome_keeps_late_rename_and_resets_connected_at() {
        let (relay_ch, mut relay_peer) = mock_pair("relay-base");
        let (lan_ch, mut lan_peer) = mock_pair("lan-bad");
        let dialer = Arc::new(ScriptedDialer::new());
        dialer.push_lan(DialStep::Err("lan down"));
        dialer.push_relay(DialStep::Ready(relay_ch));
        dialer.push_lan(DialStep::Ready(lan_ch));
        let timing = ConnTiming {
            heartbeat_interval: Duration::from_secs(60),
            heartbeat_timeout: Duration::from_secs(5),
            min_healthy_duration: Duration::from_secs(10),
            switchback_interval: Duration::from_secs(11),
            switchback_probe_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
            lan_degrade_cooldown: Duration::from_secs(60),
            ..ConnTiming::default()
        };
        let TestConn {
            mut events,
            state_rx,
            rpc_tx,
            cancel_tx,
            join,
            ..
        } = spawn_test_conn(dialer, auto_config(NetworkMode::Auto), timing);

        let epoch = connect_and_ack(&mut relay_peer, &mut events, &state_rx, 1).await;
        // 先在中继稳态停留超过 min_healthy_duration，再挂一条在途改名响应并触发切链。
        tokio::time::advance(Duration::from_secs(10)).await;
        let rename_rx = submit_rpc(
            &rpc_tx,
            epoch,
            Command::GetHubSettings,
            Duration::from_secs(30),
        )
        .await;
        let ClientFrame::Request { id: rename_id, .. } = relay_peer.next_frame().await else {
            panic!("预期 GetHubSettings 请求");
        };
        tokio::time::advance(Duration::from_millis(1100)).await;
        assert!(matches!(
            lan_peer.next_frame().await,
            ClientFrame::Hello { .. }
        ));
        // 新 LAN Welcome 带回未变名称 "Hub"（不应推进修订号）。
        lan_peer.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: ServerInfo {
                node_id: "hub-r".into(),
                name: "Hub".into(),
                version: "0.1.0".into(),
                platform: "test".into(),
                data_dir: "/tmp/.meshagent".into(),
                log_path: "/tmp/.meshagent/server.log".into(),
            },
            latest_seq: 2,
            link: None,
            lan_addrs: Vec::new(),
        });
        wait_state(&mut events, |s| {
            matches!(
                s,
                ConnectionState::Connected {
                    via: ConnectionVia::Lan,
                    latest_seq: 2,
                    ..
                }
            )
        })
        .await;
        // 随后旧中继排空通道返回改名结果 "新名字"：不得被未变 Welcome 的修订号吞掉。
        relay_peer.send(&ServerFrame::Response {
            id: rename_id,
            result: RpcResult::Ok(Box::new(Reply::HubSettings(HubSettings {
                name: "新名字".into(),
                idle_minutes: 30,
                delegated_models: Default::default(),
                max_running_children: mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN,
                relay_url: None,
                auto_compact: Default::default(),
                claude_cache_ttl: Default::default(),
                browser_mcp_enabled: true,
                model_prefs: Default::default(),
            }))),
        });
        assert!(matches!(
            timeout(BOUND, rename_rx).await,
            Ok(Ok(Ok(Reply::HubSettings(ref s)))) if s.name == "新名字"
        ));
        timeout(BOUND, async {
            loop {
                if matches!(
                    &state_rx.borrow().0,
                    ConnectionState::Connected { server, .. } if server.name == "新名字"
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("旧连接排空返回的改名必须同步到新连接状态");

        // 切链到 LAN 后立即秒断（远小于 10s min_healthy_duration）：不得误复用旧中继时长跳过退避/降级。
        lan_peer.close_inbound();
        wait_state(&mut events, |s| {
            matches!(s, ConnectionState::Reconnecting { attempt: 1 })
        })
        .await;
        let _ = cancel_tx.send(true);
        let _ = timeout(BOUND, join).await;
    }

    #[tokio::test(start_paused = true)]
    async fn wake_replacement_drains_slow_rpc_with_full_request_timeout() {
        let (ch1, mut peer1) = mock_pair("wake-old");
        let (ch2, mut peer2) = mock_pair("wake-new");
        let dialer = Arc::new(ScriptedDialer::new());
        dialer.push_lan(DialStep::Ready(ch1));
        dialer.push_lan(DialStep::Ready(ch2));
        let timing = ConnTiming {
            heartbeat_interval: Duration::from_secs(60),
            heartbeat_timeout: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(4),
            probe_race_delay: Duration::from_millis(20),
            request_timeout: Duration::from_secs(30),
            ..ConnTiming::default()
        };
        let TestConn {
            mut events,
            state_rx,
            rpc_tx,
            wake_tx,
            cancel_tx,
            join,
            ..
        } = spawn_test_conn(dialer, auto_config(NetworkMode::LanOnly), timing);
        let epoch = connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;
        let slow_rx = submit_rpc(
            &rpc_tx,
            epoch,
            Command::RenameCurrentLink {
                name: "新名".into(),
            },
            Duration::from_secs(30),
        )
        .await;
        let ClientFrame::Request { id: slow_id, .. } = peer1.next_frame().await else {
            panic!("预期慢 RPC");
        };
        wake_tx.send_modify(|_| {});
        tokio::time::advance(Duration::from_millis(30)).await;
        assert!(matches!(
            peer2.next_frame().await,
            ClientFrame::Hello { .. }
        ));
        peer2.send(&ServerFrame::Welcome {
            protocol_version: PROTOCOL_VERSION,
            server: ServerInfo {
                node_id: "hub-r".into(),
                name: "Hub".into(),
                version: "0.1.0".into(),
                platform: "test".into(),
                data_dir: "/tmp/.meshagent".into(),
                log_path: "/tmp/.meshagent/server.log".into(),
            },
            latest_seq: 2,
            link: None,
            lan_addrs: Vec::new(),
        });
        wait_state(&mut events, |s| {
            matches!(s, ConnectionState::Connected { latest_seq: 2, .. })
        })
        .await;
        // 推进超过 4s probe_limit（8s < 30s request_timeout），旧连接排空不得误杀在途慢 RPC。
        tokio::time::advance(Duration::from_secs(8)).await;
        peer1.send(&empty_links_response(slow_id));
        assert!(matches!(
            timeout(BOUND, slow_rx).await,
            Ok(Ok(Ok(Reply::Links { .. })))
        ));
        let _ = cancel_tx.send(true);
        let _ = timeout(BOUND, join).await;
    }
}
