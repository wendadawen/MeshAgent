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

#[tokio::test]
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
    let (paused_tick_tx, mut paused_tick_rx) = mpsc::unbounded_channel();
    let timing = BridgeTiming {
        ping_interval: Duration::from_millis(15),
        max_missed_pongs: 2,
        paused_tick_tx: Some(paused_tick_tx),
        ..BridgeTiming::default()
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

#[tokio::test]
async fn small_messages_bypass_exhausted_large_budget_and_large_times_out() {
    // 模拟 Tokio batch_semaphore FIFO 队头阻塞：大请求预扣剩余许可使 permits 归零并挂起等待。
    let budget = Arc::new(Semaphore::new(20));
    let held = Arc::clone(&budget)
        .try_acquire_many_owned(12)
        .expect("预占部分许可");
    let waiter_budget = Arc::clone(&budget);
    let waiter_ready = Arc::new(Notify::new());
    let waiter_ready_tx = Arc::clone(&waiter_ready);
    let waiter = tokio::spawn(async move {
        waiter_ready_tx.notify_one();
        let _p = waiter_budget.acquire_many_owned(20).await;
    });
    waiter_ready.notified().await;
    timeout(Duration::from_secs(1), async {
        while budget.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待 FIFO 大消息等待者占满并阻塞信号量");

    // 1. 小消息（≤64 KiB）豁免全局大消息预算，即使信号量被大请求卡死也能立刻穿透。
    let (mut small_link, small_left) = pair().await;
    let (mut small_hub, small_right) = pair().await;
    let small_timing = BridgeTiming {
        budget: Arc::clone(&budget),
        budget_wait_timeout: Duration::from_millis(80),
        ..BridgeTiming::default()
    };
    let small_bridge = tokio::spawn(pipe_bidirectional_with_timing(
        small_left,
        small_right,
        Vec::new(),
        small_timing,
    ));
    timeout(Duration::from_secs(1), async {
        small_link
            .send(Message::binary(vec![7u8; 64]))
            .await
            .expect("发小帧");
        let got = small_hub.next().await.expect("收小帧").expect("帧有效");
        assert_eq!(got.into_data().as_ref(), &[7u8; 64]);
        small_link.close(None).await.expect("关小帧桥");
        let end = small_bridge.await.expect("小帧桥退出");
        assert_eq!(end.reason, "link_close");
    })
    .await
    .expect("小消息不应被大消息预算饿死");

    // 2. 大消息（>64 KiB）等预算超时即断该慢桥，不再无限停读并屏蔽反向 Ping。
    let (mut large_link, large_left) = pair().await;
    let (_large_hub, large_right) = pair().await;
    let large_timing = BridgeTiming {
        budget: Arc::clone(&budget),
        budget_wait_timeout: Duration::from_millis(60),
        ..BridgeTiming::default()
    };
    let large_bridge = tokio::spawn(pipe_bidirectional_with_timing(
        large_left,
        large_right,
        Vec::new(),
        large_timing,
    ));
    large_link
        .send(Message::binary(vec![3u8; MAX_WS_FRAME_BYTES + 1]))
        .await
        .expect("发大帧");
    let end = timeout(Duration::from_secs(1), large_bridge)
        .await
        .expect("大消息等预算应有界超时")
        .expect("大帧桥退出");
    assert_eq!(end.reason, "link_budget_timeout");

    drop(held);
    waiter.abort();
}
