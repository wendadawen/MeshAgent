use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
use tokio::sync::Notify;
use tokio::time::{Duration, Instant, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;

async fn pair() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
    let (client, relay) = duplex(1024);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(relay, Role::Server, None).await,
    )
}

#[tokio::test]
async fn blocked_writer_does_not_block_reverse_traffic_or_forward_ping() {
    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let bridge = tokio::spawn(pipe_bidirectional(left, right, Vec::new()));
    timeout(Duration::from_secs(2), async {
        link.send(Message::Ping(vec![1].into()))
            .await
            .expect("探活");
        assert_eq!(
            link.next().await.transpose().expect("回复"),
            Some(Message::Pong(vec![1].into()))
        );
        // 数据大于内存管道；Hub 暂时不读，确保 link→hub 写入尚未完成。
        let large = Message::binary(vec![7; 8192]);
        link.send(large.clone()).await.expect("大消息");
        hub.send(Message::text("反向消息")).await.expect("反向发送");
        assert_eq!(
            link.next().await.transpose().expect("反向接收"),
            Some(Message::text("反向消息"))
        );
        assert_eq!(hub.next().await.transpose().expect("正向接收"), Some(large));
        link.close(None).await.expect("关闭");
        bridge.await.expect("桥接退出");
    })
    .await
    .expect("反向通信被慢写阻塞");
}

#[tokio::test(start_paused = true)]
async fn dead_link_under_one_way_hub_flood_is_reaped_by_ping_probe() {
    let (mut link_raw, left_raw) = duplex(1024);
    let left = WebSocketStream::from_raw_socket(left_raw, Role::Server, None).await;
    let (mut hub, right) = pair().await;
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(25),
        max_missed_pongs: 2,
        ..BridgeTiming::default()
    };
    let bridge = tokio::spawn(pipe_bidirectional_with_timing(
        left,
        right,
        Vec::new(),
        timing,
    ));
    // 模拟网络黑洞 Link：底层套接字吃进字节（如反代缓冲），但绝不回发任何 Pong 或上行帧。
    let blackhole = tokio::spawn(async move {
        let mut total = 0usize;
        let mut buf = [0u8; 512];
        while let Ok(n) = link_raw.read(&mut buf).await {
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    });
    // Hub 持续单向发流，验证单向活动无法掩盖 Link 失活。
    let flood = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        while hub.send(Message::text("持续事件")).await.is_ok() {
            tick.tick().await;
        }
    });
    let end = timeout(Duration::from_secs(2), bridge)
        .await
        .expect("单向推流下死桥未按期关闭")
        .expect("桥接任务退出");
    assert_eq!(end.reason, "link_ping_timeout");
    assert!(end.to_link > 0);
    let received = timeout(Duration::from_secs(1), blackhole)
        .await
        .expect("黑洞端未收到关闭")
        .expect("黑洞任务退出");
    assert!(received > 0, "黑洞端应已接收到转发帧与探活 Ping");
    flood.abort();
}

#[tokio::test]
async fn responsive_peers_stay_alive_across_multiple_ping_cycles() {
    let (link, left) = pair().await;
    let (hub, right) = pair().await;
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(25),
        max_missed_pongs: 1,
        ..BridgeTiming::default()
    };
    let bridge = tokio::spawn(pipe_bidirectional_with_timing(
        left,
        right,
        Vec::new(),
        timing,
    ));
    let respond = |mut ws: WebSocketStream<DuplexStream>| async move {
        let mut pongs = 0usize;
        while pongs < 3 {
            match ws.next().await {
                Some(Ok(Message::Ping(data))) => {
                    ws.send(Message::Pong(data)).await.expect("回 Pong");
                    pongs += 1;
                }
                Some(Ok(_)) => {}
                other => panic!("健康对端意外中断: {other:?}"),
            }
        }
        ws
    };
    let (mut link, mut hub) = timeout(Duration::from_secs(2), async {
        tokio::join!(respond(link), respond(hub))
    })
    .await
    .expect("两端响应探活超时");
    link.send(Message::text("仍在线")).await.expect("发送");
    loop {
        match timeout(Duration::from_secs(1), hub.next())
            .await
            .expect("等待转发超时")
        {
            Some(Ok(Message::Ping(data))) => hub.send(Message::Pong(data)).await.expect("Pong"),
            Some(Ok(Message::Text(text))) => {
                assert_eq!(text, "仍在线");
                break;
            }
            other => panic!("期望收到文本帧，实际: {other:?}"),
        }
    }
    link.close(None).await.expect("关闭");
    let end = timeout(Duration::from_secs(1), bridge)
        .await
        .expect("桥接未退出")
        .expect("桥接任务");
    assert_eq!(end.reason, "link_close");
    assert!(end.to_hub > 0);
}

#[test]
fn default_bridge_timing_matches_mobile_friendly_tolerance() {
    let timing = BridgeTiming::default();
    assert_eq!(timing.ping_interval, Duration::from_secs(20));
    assert_eq!(timing.max_missed_pongs, 3);
}

#[tokio::test]
async fn slow_large_transfer_does_not_trigger_false_ping_timeout_on_sender() {
    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(20),
        max_missed_pongs: 2,
        ..BridgeTiming::default()
    };
    let bridge = tokio::spawn(pipe_bidirectional_with_timing(
        left,
        right,
        Vec::new(),
        timing,
    ));
    let large = vec![42u8; 160 * 1024];
    let expected = large.clone();
    let release_hub = Arc::new(Notify::new());
    let wait_release = Arc::clone(&release_hub);

    // Hub 故意等 Link 完成 4 轮 Ping/Pong（远超 max_missed_pongs = 2）后再开始消费大帧，
    // 验证写端分片背压期间读泵仍持续刷新 link_seen，绝不误杀健康大文件上传。
    let hub_task = tokio::spawn(async move {
        wait_release.notified().await;
        loop {
            match hub.next().await {
                Some(Ok(Message::Ping(d))) => hub.send(Message::Pong(d)).await.expect("Pong"),
                Some(Ok(Message::Binary(data))) => {
                    assert_eq!(data.as_ref(), expected.as_slice());
                    break;
                }
                other => panic!("期望完整大帧，实际: {other:?}"),
            }
        }
        hub
    });

    let end = timeout(Duration::from_secs(3), async {
        link.send(Message::binary(large)).await.expect("发送大帧");
        let mut pongs = 0usize;
        while pongs < 4 {
            match link.next().await {
                Some(Ok(Message::Ping(d))) => {
                    link.send(Message::Pong(d)).await.expect("回 Pong");
                    pongs += 1;
                }
                Some(Ok(Message::Pong(_))) => {}
                other => panic!("大帧写背压期间 Link 不应被误杀: {other:?}"),
            }
        }
        release_hub.notify_one();
        let _hub = hub_task.await.expect("Hub 接收大帧");
        link.close(None).await.expect("关闭");
        bridge.await.expect("桥接退出")
    })
    .await
    .expect("慢速大帧测试超时");
    assert_eq!(end.reason, "link_close");
    assert!(end.to_hub >= (160 * 1024) as u64);
}

#[tokio::test]
async fn slow_receiver_with_three_consecutive_large_messages_is_not_killed() {
    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let (paused_tick_tx, mut paused_tick_rx) = tokio::sync::mpsc::unbounded_channel();
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(15),
        max_missed_pongs: 2,
        paused_tick_tx: Some(paused_tick_tx),
    };
    let bridge = tokio::spawn(pipe_bidirectional_with_timing(
        left,
        right,
        Vec::new(),
        timing,
    ));
    let payloads: Vec<Vec<u8>> = (1u8..=3).map(|tag| vec![tag; 160 * 1024]).collect();
    let expected = payloads.clone();
    let release_hub = Arc::new(Notify::new());
    let wait_release = Arc::clone(&release_hub);

    let sender = tokio::spawn(async move {
        for payload in payloads {
            link.send(Message::binary(payload))
                .await
                .expect("连续大帧发送");
        }
        link.close(None).await.expect("关闭");
    });
    let receiver = tokio::spawn(async move {
        wait_release.notified().await;
        let mut got = Vec::new();
        while got.len() < 3 {
            match hub.next().await {
                Some(Ok(Message::Ping(d))) => {
                    hub.send(Message::Pong(d)).await.expect("回 Pong");
                }
                Some(Ok(Message::Binary(data))) => {
                    got.push(data.to_vec());
                }
                other => panic!("连续大消息背压期间意外中断: {other:?}"),
            }
        }
        assert_eq!(got, expected);
    });

    // 显式等待反向探活在背压暂停态下跨过 5 轮周期（远超 max_missed_pongs = 2），确认不误杀健康发送端。
    timeout(Duration::from_secs(3), async {
        for _ in 0..5 {
            paused_tick_rx.recv().await.expect("应观察到背压期探活轮次");
        }
    })
    .await
    .expect("等待多帧背压探活轮次超时");
    release_hub.notify_one();

    let end = timeout(Duration::from_secs(5), async {
        sender.await.expect("发送任务完成");
        receiver.await.expect("接收任务完成");
        bridge.await.expect("桥接正常退出")
    })
    .await
    .expect("慢接收端 + 3 条连续大消息超时");
    assert_eq!(end.reason, "link_close");
    assert_eq!(end.to_hub, (3 * 160 * 1024) as u64);
}

#[tokio::test]
async fn read_error_cancels_blocked_writer_immediately_without_waiting_close_timeout() {
    let (mut link_raw, left_raw) = duplex(1024);
    let left = WebSocketStream::from_raw_socket(left_raw, Role::Server, None).await;
    let (_hub_blocked, right) = pair().await;
    // 早到一条大消息让 write_pump 阻塞在慢/不读的 hub_tx 上。
    let early = vec![Message::binary(vec![9u8; 64 * 1024])];
    let started = Instant::now();
    let bridge = tokio::spawn(pipe_bidirectional(left, right, early));
    // 写入非法保留位 WebSocket 帧触发 link_read_error。
    link_raw
        .write_all(&[0xF2, 0x80, 0x00, 0x00, 0x00, 0x00])
        .await
        .expect("注入非法帧");
    let end = timeout(Duration::from_secs(1), bridge)
        .await
        .expect("读错后不应白等 RELAY_CLOSE_TIMEOUT(2s)")
        .expect("桥接退出");
    assert_eq!(end.reason, "link_read_error");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "读错退出耗时过长: {:?}",
        started.elapsed()
    );
}

async fn tight_pair(buf: usize) -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
    use mesh_transport::shared::ws_config;

    let (client, relay) = duplex(buf);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, Some(ws_config())).await,
        WebSocketStream::from_raw_socket(relay, Role::Server, Some(ws_config())).await,
    )
}

async fn recv_binary_with_pong(ws: &mut WebSocketStream<DuplexStream>) -> Bytes {
    loop {
        match ws.next().await {
            Some(Ok(Message::Ping(d))) => ws.send(Message::Pong(d)).await.expect("回 Pong"),
            Some(Ok(Message::Binary(d))) => return d,
            other => panic!("期望收到二进制帧，实际: {other:?}"),
        }
    }
}

#[tokio::test]
async fn large_4mib_bidirectional_transfer_with_tight_ws_config_succeeds() {
    let (link, left) = tight_pair(16 * 1024).await;
    let (hub, right) = tight_pair(16 * 1024).await;
    let quota = InflightQuota::default();
    let initial = quota.available_global();
    let bridge = tokio::spawn(pipe_bidirectional_with_quota(
        left,
        right,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let (mut link_tx, mut link_rx) = link.split();
    let (mut hub_tx, mut hub_rx) = hub.split();
    let to_hub_data = Bytes::from(vec![0x5Au8; 4 * 1024 * 1024 + 11]);
    let to_link_data = Bytes::from(vec![0xA5u8; 4 * 1024 * 1024 + 23]);

    let end = timeout(Duration::from_secs(10), async {
        let (s1, s2, got_hub, got_link) = tokio::join!(
            send_fragmented(&mut link_tx, to_hub_data.clone(), Data::Binary),
            send_fragmented(&mut hub_tx, to_link_data.clone(), Data::Binary),
            hub_rx.next(),
            link_rx.next(),
        );
        s1.expect("Link->Hub 4 MiB 发送不应报 WriteBufferFull");
        s2.expect("Hub->Link 4 MiB 发送不应报 WriteBufferFull");
        assert_eq!(
            got_hub.transpose().expect("hub ok"),
            Some(Message::Binary(to_hub_data.clone()))
        );
        assert_eq!(
            got_link.transpose().expect("link ok"),
            Some(Message::Binary(to_link_data.clone()))
        );
        link_tx.close().await.expect("关闭");
        bridge.await.expect("桥接退出")
    })
    .await
    .expect("4 MiB 双向中继转发超时");
    assert_eq!(end.reason, "link_close");
    assert_eq!(end.to_hub, to_hub_data.len() as u64);
    assert_eq!(end.to_link, to_link_data.len() as u64);
    assert_eq!(quota.available_global(), initial, "结束后全局配额必须归还");
}

#[tokio::test]
async fn inflight_byte_backpressure_pauses_upstream_without_starving_heartbeat() {
    let (mut link, left) = pair().await;
    let (mut hub, right) = pair().await;
    let (paused_tick_tx, mut paused_tick_rx) = tokio::sync::mpsc::unbounded_channel();
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(15),
        max_missed_pongs: 2,
        paused_tick_tx: Some(paused_tick_tx),
    };
    // 单方向反压阈值 32 KiB、全局 64 KiB：单条 48 KiB 消息即触发单方向 PauseGuard，同时保留 16 KiB 供反向直通。
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);
    let bridge = tokio::spawn(pipe_bidirectional_with_quota(
        left,
        right,
        Vec::new(),
        timing,
        quota.clone(),
    ));

    let msg1 = vec![0x11u8; 48 * 1024];
    let msg2 = vec![0x22u8; 48 * 1024];
    let (exp1, exp2) = (msg1.clone(), msg2.clone());
    let release_hub = Arc::new(Notify::new());
    let wait_release = Arc::clone(&release_hub);

    let sender = tokio::spawn(async move {
        link.send(Message::binary(msg1)).await.expect("发消息 1");
        link.send(Message::binary(msg2)).await.expect("发消息 2");
        loop {
            match link.next().await {
                Some(Ok(Message::Ping(d))) => link.send(Message::Pong(d)).await.expect("回 Pong"),
                Some(Ok(Message::Text(t))) => {
                    assert_eq!(t, "反向不阻塞");
                    break;
                }
                other => panic!("Link 期望收到反向消息，实际: {other:?}"),
            }
        }
        link.close(None).await.expect("关闭");
    });

    let receiver = tokio::spawn(async move {
        wait_release.notified().await;
        hub.send(Message::text("反向不阻塞"))
            .await
            .expect("发反向消息");
        assert_eq!(
            recv_binary_with_pong(&mut hub).await.as_ref(),
            exp1.as_slice()
        );
        assert_eq!(
            recv_binary_with_pong(&mut hub).await.as_ref(),
            exp2.as_slice()
        );
    });

    timeout(Duration::from_secs(3), async {
        for _ in 0..4 {
            paused_tick_rx
                .recv()
                .await
                .expect("应观察到反压暂停态下的探活轮次");
        }
    })
    .await
    .expect("等待反压暂停态探活轮次超时");
    assert!(
        quota.available_global() <= 16 * 1024,
        "在途大消息必须占用全局配额"
    );
    release_hub.notify_one();

    let end = timeout(Duration::from_secs(5), async {
        sender.await.expect("sender");
        receiver.await.expect("receiver");
        bridge.await.expect("bridge")
    })
    .await
    .expect("反压恢复传输超时");
    assert_eq!(end.reason, "link_close");
    assert_eq!(
        quota.available_global(),
        64 * 1024,
        "传输结束后全局配额必须完全归还"
    );
}

#[tokio::test]
async fn global_quota_backpressure_and_zero_leak_on_cancel() {
    let quota = InflightQuota::new(64 * 1024, 32 * 1024);

    let (mut link1, left1) = pair().await;
    let (_hub1_stalled, right1) = pair().await;
    let bridge1 = tokio::spawn(pipe_bidirectional_with_quota(
        left1,
        right1,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let fill_task = tokio::spawn(async move {
        let _ = link1.send(Message::binary(vec![0x77u8; 64 * 1024])).await;
        link1
    });

    timeout(Duration::from_secs(2), async {
        while quota.available_global() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待桥 1 占满全局配额超时");

    let (mut link2, left2) = pair().await;
    let (mut hub2, right2) = pair().await;
    let (paused_tick_tx, mut paused_tick_rx) = tokio::sync::mpsc::unbounded_channel();
    let timing2 = BridgeTiming {
        ping_interval: Duration::from_millis(15),
        // 留足轮次观察 3 次 PauseGuard，避免尚未开始读取的 hub2 提前触发 Ping 超时。
        max_missed_pongs: 4,
        paused_tick_tx: Some(paused_tick_tx),
    };
    let bridge2 = tokio::spawn(pipe_bidirectional_with_quota(
        left2,
        right2,
        Vec::new(),
        timing2,
        quota.clone(),
    ));
    let send2 = tokio::spawn(async move {
        link2
            .send(Message::binary(vec![0x88u8; 16 * 1024]))
            .await
            .expect("桥 2 发送");
        link2
    });
    timeout(Duration::from_secs(2), async {
        for _ in 0..3 {
            paused_tick_rx
                .recv()
                .await
                .expect("桥 2 全局背压期间应进入 PauseGuard");
        }
    })
    .await
    .expect("等待桥 2 全局背压暂停轮次超时");

    // 取消桥 1：验证其占用的 64 KiB 全局配额 100% 归还并立即唤醒桥 2
    bridge1.abort();
    let _ = bridge1.await;
    fill_task.abort();

    let got2 = timeout(Duration::from_secs(3), recv_binary_with_pong(&mut hub2))
        .await
        .expect("桥 1 取消后桥 2 应立即解除背压并转发");
    assert_eq!(got2.as_ref(), vec![0x88u8; 16 * 1024].as_slice());

    let mut link2 = send2.await.expect("send2");
    link2.close(None).await.expect("关闭桥 2");
    let end2 = timeout(Duration::from_secs(2), bridge2)
        .await
        .expect("桥 2 退出超时")
        .expect("桥 2 任务");
    let (end_link, end_global) = (end2.reason, quota.available_global());
    assert_eq!(end_link, "link_close");
    assert_eq!(end_global, 64 * 1024, "取消与关闭后全局配额必须零泄漏");
}
