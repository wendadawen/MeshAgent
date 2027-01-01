use super::*;

#[tokio::test(start_paused = true)]
async fn full_unlock_queue_waits_for_capacity_and_control_rotation_recovers() {
    let (tx, mut rx) = mpsc::channel(1);
    let (slot_tx, slot_rx) = watch::channel(Some(tx.clone()));
    let permit = tx.reserve().await.expect("占满队列");
    let request = request_unlock(slot_rx.clone(), "等待空位".into());
    tokio::pin!(request);
    assert!(futures_util::poll!(&mut request).is_pending());
    drop(permit);
    let responder = async {
        let next = rx.recv().await.expect("队列恢复后应投递请求");
        assert_eq!(next.conn_id, "等待空位");
        next.ack.send(true).expect("确认放行");
    };
    let (result, _) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(request, responder)
    })
    .await
    .expect("未能在队列恢复后放行");
    result.expect("放行");

    // 控制通道已完成切代后发起的 unlock 自动命中新代际，不因旧通道释放误杀。
    drop(rx);
    let (tx2, mut rx2) = mpsc::channel(1);
    slot_tx.send_replace(Some(tx2));
    let req2 = request_unlock(slot_rx.clone(), "切代放行".into());
    let rotated = async move {
        let next = rx2.recv().await.expect("新通道应收到放行请求");
        assert_eq!(next.conn_id, "切代放行");
        next.ack.send(true).expect("确认放行");
    };
    let (res2, _) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(req2, rotated)
    })
    .await
    .expect("控制连接切代后未能在限时内放行");
    res2.expect("控制连接切代后应放行成功");

    // 控制通道短暂闪断重连时在宽限窗内等待新代际并幂等放行；监听关闭立即失败。
    slot_tx.send_replace(None);
    let req3 = request_unlock(slot_rx.clone(), "闪断恢复".into());
    let (tx3, mut rx3) = mpsc::channel(1);
    let reconnect = async {
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        slot_tx.send_replace(Some(tx3));
        let next = rx3.recv().await.expect("重连后应收到放行请求");
        assert_eq!(next.conn_id, "闪断恢复");
        next.ack.send(true).expect("确认放行");
    };
    tokio::time::timeout(UNLOCK_TIMEOUT, async {
        tokio::join!(biased;req3, reconnect)
    })
    .await
    .expect("限时恢复")
    .0
    .expect("闪断重连应恢复放行");
    slot_tx.send_replace(None);
    let start = Instant::now();
    assert!(
        request_unlock(slot_rx.clone(), "持续离线".into())
            .await
            .is_err()
    );
    assert_eq!(start.elapsed(), UNLOCK_TIMEOUT);
    drop(slot_tx);
    assert!(matches!(
        request_unlock(slot_rx, "通道已断".into()).await,
        Err(TransportError::Io(_))
    ));
}

#[test]
fn pending_unlock_preserves_original_waiter_and_reclaims_cancellations() {
    let mut pending = PendingUnlocks::default();
    let (tx, mut rx) = oneshot::channel();
    assert!(pending.register("active", tx));
    let (dup, mut duplicate) = oneshot::channel();
    assert!(!pending.register("active", dup));
    assert_eq!(duplicate.try_recv(), Ok(false));
    let (cancelled, old) = oneshot::channel();
    assert!(pending.register("retry", cancelled));
    drop(old);
    let (retry, mut fresh) = oneshot::channel();
    assert!(pending.register("retry", retry));
    pending.resolve("active", true);
    pending.resolve("retry", false);
    assert_eq!(rx.try_recv(), Ok(true));
    assert_eq!(fresh.try_recv(), Ok(false));
}

#[tokio::test]
async fn control_pong_flush_times_out_well_before_unlock_timeout() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct StalledFlushSink;
    impl futures_util::Sink<Message> for StalledFlushSink {
        type Error = std::io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    assert!(
        CONTROL_PONG_TIMEOUT <= Duration::from_secs(4) && CONTROL_PONG_TIMEOUT < UNLOCK_TIMEOUT
    );
    let mut stalled = StalledFlushSink;
    let started = Instant::now();
    assert!(!flush_control_pong(&mut stalled, Duration::from_millis(60)).await);
    assert!(started.elapsed() < Duration::from_secs(1));
    let mut healthy = Box::pin(futures_util::sink::unfold((), |(), _: Message| {
        std::future::ready(Ok::<(), std::io::Error>(()))
    }));
    assert!(flush_control_pong(&mut healthy, CONTROL_PONG_TIMEOUT).await);
}
