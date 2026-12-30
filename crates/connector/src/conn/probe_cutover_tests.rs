//! 切链同名称 `Welcome` 保留滞后改名、`connected_at` 重置与唤醒替换慢 RPC 排空回归测试。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ClientFrame, Command, HubSettings, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame, ServerInfo,
};
use tokio::time::timeout;

use crate::conn::ConnTiming;
use crate::conn::test_harness::{
    BOUND, DialStep, ScriptedDialer, TestConn, auto_config, connect_and_ack, empty_links_response,
    mock_pair, spawn_test_conn, submit_rpc, wait_state,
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
    let slow_rx = submit_rpc(&rpc_tx, epoch, Command::ListLinks, Duration::from_secs(30)).await;
    let ClientFrame::Request { id: slow_id, .. } = peer1.next_frame().await else {
        panic!("预期慢 RPC");
    };
    let _ = wake_tx.send(1);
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
