//! 无囤积在途字节配额池回归测试：验证大帧等待不触发全中继小帧 HoL 阻塞且取消零泄漏。

use futures_util::{SinkExt, StreamExt};
use mesh_transport::shared::send_fragmented;
use tokio::io::{DuplexStream, duplex};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::*;
use crate::pipe::{BridgeTiming, pipe_bidirectional_with_quota};

async fn ws_pair(buf: usize) -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
    let (client, relay) = duplex(buf);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(relay, Role::Server, None).await,
    )
}

#[tokio::test]
async fn large_waiter_does_not_hoard_remaining_quota_or_hol_block_small_bridges() {
    // 选用超过 64 KiB 分片阈值的缩尺配额（256 KiB / 128 KiB / 129 KiB），在完整验证多片重组与无囤积配额的同时避免 Debug 低核 CI 下 33 MiB 掩码耗时触发探活超时。
    const KIB: usize = 1024;
    let quota = InflightQuota::new(256 * KIB, 16 * KIB);

    // 1. 桥 1 占住 128 KiB 全局在途配额（Hub 1 暂不消费）
    let (mut link1, left1) = ws_pair(64 * KIB).await;
    let (_hub1_stalled, right1) = ws_pair(4096).await;
    let bridge1 = tokio::spawn(pipe_bidirectional_with_quota(
        left1,
        right1,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let send1 = tokio::spawn(async move {
        let _ = send_fragmented(
            &mut link1,
            Bytes::from(vec![0x11u8; 128 * KIB]),
            Data::Binary,
        )
        .await;
        link1
    });
    timeout(Duration::from_secs(5), async {
        while quota.available_global() > 128 * KIB {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("等待桥 1 占用 128 KiB 超时");
    assert_eq!(quota.available_global(), 128 * KIB);

    // 2. 桥 2 申请 129 KiB（大于剩余 128 KiB）：必须挂起等待且绝不囤积剩余 128 KiB
    let (mut link2, left2) = ws_pair(64 * KIB).await;
    let (mut hub2, right2) = ws_pair(64 * KIB).await;
    let (paused_tx, mut paused_rx) = tokio::sync::mpsc::unbounded_channel();
    let timing2 = BridgeTiming {
        ping_interval: Duration::from_millis(50),
        max_missed_pongs: 4,
        paused_tick_tx: Some(paused_tx),
    };
    let bridge2 = tokio::spawn(pipe_bidirectional_with_quota(
        left2,
        right2,
        Vec::new(),
        timing2,
        quota.clone(),
    ));
    let send2 = tokio::spawn(async move {
        send_fragmented(
            &mut link2,
            Bytes::from(vec![0x22u8; 129 * KIB]),
            Data::Binary,
        )
        .await
        .expect("桥 2 发送 129 KiB");
        link2
    });
    // Hub 2 保持活跃响应探活 Ping，避免等待配额期间误触发 hub_ping_timeout，并在收帧后保持连接至优雅关闭。
    let recv2 = tokio::spawn(async move {
        loop {
            match hub2.next().await {
                Some(Ok(Message::Ping(d))) => hub2.send(Message::Pong(d)).await.expect("回 Pong"),
                Some(Ok(Message::Binary(d))) => break (d, hub2),
                other => panic!("桥 2 唤醒后期望收到 129 KiB，实际: {other:?}"),
            }
        }
    });
    timeout(Duration::from_secs(5), paused_rx.recv())
        .await
        .expect("等待桥 2 进入全局配额等待超时")
        .expect("桥 2 应已进入 PauseGuard 等待 129 KiB");
    assert_eq!(
        quota.available_global(),
        128 * KIB,
        "桥 2 等待 129 KiB 时绝不得囤积剩余 128 KiB 配额"
    );

    // 3. 桥 3 在桥 2 排队期间发送 64B 小消息：必须立即无阻塞直通，杜绝全中继 HoL 冻结
    let (mut link3, left3) = ws_pair(4096).await;
    let (mut hub3, right3) = ws_pair(4096).await;
    let bridge3 = tokio::spawn(pipe_bidirectional_with_quota(
        left3,
        right3,
        Vec::new(),
        BridgeTiming::default(),
        quota.clone(),
    ));
    let tiny = vec![0x33u8; 64];
    timeout(Duration::from_secs(1), async {
        link3
            .send(Message::binary(tiny.clone()))
            .await
            .expect("桥 3 发送 64B");
        assert_eq!(
            hub3.next().await.transpose().expect("桥 3 接收"),
            Some(Message::binary(tiny))
        );
        link3.close(None).await.expect("关闭桥 3");
        bridge3.await.expect("桥 3 退出");
    })
    .await
    .expect("桥 3 发送 64B 小消息被桥 2 HoL 阻塞");

    // 4. 取消桥 1 立即归还 128 KiB -> 桥 2 立刻唤醒并完整交付 129 KiB -> 结束后 100% 归还零泄漏
    bridge1.abort();
    let _ = bridge1.await;
    send1.abort();

    let (got2, _hub2) = timeout(Duration::from_secs(5), recv2)
        .await
        .expect("桥 1 释放后桥 2 未及时唤醒")
        .expect("recv2 任务");
    assert_eq!(got2.len(), 129 * KIB);

    let mut link2 = send2.await.expect("send2");
    link2.close(None).await.expect("关闭桥 2");
    let end2 = timeout(Duration::from_secs(2), bridge2)
        .await
        .expect("桥 2 退出超时")
        .expect("桥 2 任务");
    assert_eq!(end2.reason, "link_close");
    assert_eq!(
        quota.available_global(),
        256 * KIB,
        "全部结束后配额必须 100% 归还"
    );
}
