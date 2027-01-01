//! 旧健康连接排空回收与 `Reply::HubSettings` 名称同步回归测试。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mesh_protocol::{HubSettings, Reply, RpcResult, ServerFrame, ServerInfo};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::conn::test_harness::mock_pair;
use crate::traits::{ConnectionState, ConnectionVia};

use super::super::io::{ConnIo, Pending, PendingWaiter};
use super::{DrainContext, spawn_drain_healthy_conn};

#[tokio::test]
async fn drain_healthy_conn_reaps_abandoned_waiter_before_timeout() {
    let (ch, _peer) = mock_pair("drain-test");
    let io = ConnIo::start(ch);
    let (tx, rx) = oneshot::channel();
    let pending = Pending::from([(
        7,
        PendingWaiter {
            retry: None,
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    )]);
    let (state_tx, _state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let mut drain_tasks = JoinSet::new();
    let started = Instant::now();
    spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        DrainContext {
            hub_names: Arc::new(StdMutex::new(HashMap::new())),
            active_gens: Arc::new(StdMutex::new(HashMap::from([("h-drain".into(), 1u64)]))),
            state_tx,
            conn_gen: 1,
            hub_id: "h-drain".into(),
            base_name_rev: None,
        },
        Duration::from_secs(30),
    );
    // 立即丢弃调用方接收端，排空任务应通过定时 reap_abandoned 很快退出，而非拖满 30s。
    drop(rx);
    timeout(Duration::from_secs(2), async {
        drain_tasks.join_next().await;
    })
    .await
    .expect("放弃的在途请求应触发排空任务提前退出");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn drain_healthy_conn_updates_hub_names_on_hub_settings_reply_only_for_current_gen() {
    let (ch, peer) = mock_pair("drain-settings");
    let io = ConnIo::start(ch);
    let (tx, rx) = oneshot::channel();
    let pending = Pending::from([(
        9,
        PendingWaiter {
            retry: None,
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    )]);
    let hub_names = Arc::new(StdMutex::new(HashMap::from([(
        "h-sw".into(),
        (1u64, "LAN旧Welcome名".into()),
    )])));
    let active_gens = Arc::new(StdMutex::new(HashMap::from([("h-sw".into(), 1u64)])));
    let (state_tx, state_rx) = watch::channel((
        ConnectionState::Connected {
            server: Box::new(ServerInfo {
                node_id: "h-sw".into(),
                name: "LAN旧Welcome名".into(),
                version: "0.8.0".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            }),
            latest_seq: 1,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
            link: None,
            conn_gen: 2,
            lan_urls: Vec::new(),
        },
        1,
    ));
    let mut drain_tasks = JoinSet::new();
    spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        DrainContext {
            hub_names: Arc::clone(&hub_names),
            active_gens: Arc::clone(&active_gens),
            state_tx,
            conn_gen: 1,
            hub_id: "h-sw".into(),
            base_name_rev: hub_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get("h-sw")
                .map(|(r, _)| *r),
        },
        Duration::from_secs(5),
    );
    peer.send(&ServerFrame::Response {
        id: 9,
        result: RpcResult::Ok(Box::new(Reply::HubSettings(HubSettings {
            name: "在途改名结果".into(),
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
    let reply = timeout(Duration::from_secs(2), rx)
        .await
        .expect("收到排空响应")
        .expect("通道")
        .expect("HubSettings");
    assert!(matches!(reply, Reply::HubSettings(ref s) if s.name == "在途改名结果"));
    let recorded = hub_names
        .lock()
        .unwrap()
        .get("h-sw")
        .cloned()
        .expect("应同步最新名称");
    assert_eq!(recorded.1, "在途改名结果");
    assert!(matches!(
        &state_rx.borrow().0,
        ConnectionState::Connected { server, .. } if server.name == "在途改名结果"
    ));
    timeout(Duration::from_secs(2), async {
        drain_tasks.join_next().await;
    })
    .await
    .expect("排空应退出");
}

#[tokio::test]
async fn drain_healthy_conn_ignores_hub_settings_reply_for_stale_gen() {
    let (ch, peer) = mock_pair("drain-stale-gen");
    let io = ConnIo::start(ch);
    let (tx, rx) = oneshot::channel();
    let pending = Pending::from([(
        11,
        PendingWaiter {
            retry: None,
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    )]);
    let hub_names = Arc::new(StdMutex::new(HashMap::from([(
        "h-sw".into(),
        (9u64, "新槽位名".into()),
    )])));
    // active_gens 已切至新代际 2，旧代际 1 的排空响应绝不能覆盖 hub_names。
    let active_gens = Arc::new(StdMutex::new(HashMap::from([("h-sw".into(), 2u64)])));
    let (state_tx, state_rx) = watch::channel((ConnectionState::Connecting, 0));
    let mut drain_tasks = JoinSet::new();
    spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        DrainContext {
            hub_names: Arc::clone(&hub_names),
            active_gens,
            state_tx,
            conn_gen: 1,
            hub_id: "h-sw".into(),
            base_name_rev: hub_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get("h-sw")
                .map(|(r, _)| *r),
        },
        Duration::from_secs(5),
    );
    peer.send(&ServerFrame::Response {
        id: 11,
        result: RpcResult::Ok(Box::new(Reply::HubSettings(HubSettings {
            name: "旧代际名".into(),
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
        timeout(Duration::from_secs(2), rx).await,
        Ok(Ok(Ok(Reply::HubSettings(_))))
    ));
    assert_eq!(hub_names.lock().unwrap().get("h-sw").unwrap().1, "新槽位名");
    assert!(matches!(state_rx.borrow().0, ConnectionState::Connecting));
    timeout(Duration::from_secs(2), async {
        drain_tasks.join_next().await;
    })
    .await
    .expect("排空应退出");
}

#[tokio::test]
async fn switchback_stale_welcome_keeps_concurrent_rename_and_cancel_joins_drain() {
    use crate::conn::ConnTiming;
    use crate::conn::test_harness::{
        BOUND, DialStep, ScriptedDialer, TestConn, auto_config, connect_and_ack, spawn_test_conn,
        submit_rpc, wait_state,
    };
    use crate::traits::NetworkMode;
    use mesh_protocol::{ClientFrame, Command, PROTOCOL_VERSION};

    let (ch1, mut peer1) = mock_pair("relay-old");
    let (ch2, mut peer2) = mock_pair("lan-switchback");
    let dialer = Arc::new(ScriptedDialer::new());
    dialer.push_lan(DialStep::Err("lan down"));
    dialer.push_relay(DialStep::Ready(ch1));
    dialer.push_lan(DialStep::Ready(ch2));
    let timing = ConnTiming {
        heartbeat_interval: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(5),
        switchback_interval: Duration::from_millis(10),
        switchback_probe_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(30),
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

    let epoch = connect_and_ack(&mut peer1, &mut events, &state_rx, 1).await;

    // 等局域网探优拨通并已发出 Hello（此时 spawn_replacement 已捕获旧 base_name_rev），暂不回 Welcome。
    assert!(matches!(
        peer2.next_frame().await,
        ClientFrame::Hello { .. }
    ));

    // 在局域网探优握手完成前，中继旧连接上完成一次 HubSettings 改名推进修订号。
    let rename_rx = submit_rpc(
        &rpc_tx,
        epoch,
        Command::GetHubSettings,
        Duration::from_secs(5),
    )
    .await;
    let ClientFrame::Request { id: rename_id, .. } = peer1.next_frame().await else {
        panic!("预期 GetHubSettings 请求");
    };
    peer1.send(&ServerFrame::Response {
        id: rename_id,
        result: RpcResult::Ok(Box::new(Reply::HubSettings(HubSettings {
            name: "并发改名".into(),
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
        Ok(Ok(Ok(Reply::HubSettings(_))))
    ));

    // 再挂一条未决 RPC 使切链后进入 spawn_drain_healthy_conn，随后 peer2 以旧名称 "Hub" 完成握手接管。
    let pending_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(5)).await;
    assert!(matches!(
        peer1.next_frame().await,
        ClientFrame::Request { .. }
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

    // 旧 Welcome("Hub") 修订号已过期，绝不得覆写 "并发改名"。
    assert!(matches!(
        &state_rx.borrow().0,
        ConnectionState::Connected { server, .. } if server.name == "并发改名"
    ));

    // 取消主连接必须等待排空任务彻底退出，join 返回时在途等待者已立即关闭。
    let _ = cancel_tx.send(true);
    timeout(BOUND, join)
        .await
        .expect("主任务应按时退出")
        .expect("无 panic");
    assert!(
        pending_rx.await.is_err(),
        "steady 退出前必须回收全部 drain_tasks"
    );
}

#[tokio::test]
async fn drain_healthy_conn_ignores_stale_hub_settings_after_new_conn_rename() {
    let (ch, peer) = mock_pair("drain-rev-guard");
    let io = ConnIo::start(ch);
    let (tx, rx) = oneshot::channel();
    let pending = Pending::from([(
        21,
        PendingWaiter {
            retry: None,
            reply_tx: tx,
            submitted_at: Instant::now(),
        },
    )]);
    let rev_old = crate::store::next_name_rev();
    let hub_names = Arc::new(StdMutex::new(HashMap::from([(
        "h-rev".into(),
        (rev_old, "切链前旧名".into()),
    )])));
    let active_gens = Arc::new(StdMutex::new(HashMap::from([("h-rev".into(), 1u64)])));
    let (state_tx, state_rx) = watch::channel((
        ConnectionState::Connected {
            server: Box::new(ServerInfo {
                node_id: "h-rev".into(),
                name: "新连接已改名".into(),
                version: "0.8.0".into(),
                platform: "macos".into(),
                data_dir: "/tmp".into(),
                log_path: "/tmp/s.log".into(),
            }),
            latest_seq: 1,
            latency_ms: Some(1),
            via: ConnectionVia::Lan,
            link: None,
            conn_gen: 2,
            lan_urls: Vec::new(),
        },
        1,
    ));
    let mut drain_tasks = JoinSet::new();
    spawn_drain_healthy_conn(
        &mut drain_tasks,
        io,
        pending,
        DrainContext {
            hub_names: Arc::clone(&hub_names),
            active_gens,
            state_tx,
            conn_gen: 1,
            hub_id: "h-rev".into(),
            base_name_rev: hub_names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get("h-rev")
                .map(|(r, _)| *r),
        },
        Duration::from_secs(5),
    );
    // 排空开始后，新连接已完成改名并推进修订号。
    let rev_new = crate::store::next_name_rev();
    hub_names
        .lock()
        .unwrap()
        .insert("h-rev".into(), (rev_new, "新连接已改名".into()));

    peer.send(&ServerFrame::Response {
        id: 21,
        result: RpcResult::Ok(Box::new(Reply::HubSettings(HubSettings {
            name: "滞后旧名".into(),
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
        timeout(Duration::from_secs(2), rx).await,
        Ok(Ok(Ok(Reply::HubSettings(_))))
    ));
    let (got_rev, got_name) = hub_names.lock().unwrap().get("h-rev").cloned().unwrap();
    assert_eq!(got_rev, rev_new, "严禁铸造更高修订号击穿守卫");
    assert_eq!(got_name, "新连接已改名");
    assert!(matches!(
        &state_rx.borrow().0,
        ConnectionState::Connected { server, .. } if server.name == "新连接已改名"
    ));
    timeout(Duration::from_secs(2), async {
        drain_tasks.join_next().await;
    })
    .await
    .expect("排空应退出");
}
