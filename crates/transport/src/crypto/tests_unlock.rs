//! EncryptedChannel 大帧解锁单飞幂等、置毒拒绝与发送取消唤醒并发接收测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{Mutex, Notify, mpsc, watch};

use super::{
    NoiseKeypair, handshake_pinned_initiator, handshake_responder, require_pinned_pub_key,
};
use crate::traits::{Channel, TransportError};

struct MemChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    label: &'static str,
}

#[async_trait]
impl Channel for MemChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        self.tx.send(payload).map_err(|_| TransportError::Closed)
    }
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.rx.lock().await.recv().await)
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
    fn peer_label(&self) -> String {
        self.label.into()
    }
}

#[tokio::test]
async fn unlock_large_frames_is_single_flight_and_rejects_poisoned_channel() {
    struct UnlockSpyChannel {
        inner: MemChannel,
        calls: Arc<AtomicUsize>,
        started: Arc<Notify>,
        release: Arc<Notify>,
        closed_now: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Channel for UnlockSpyChannel {
        async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
            self.inner.send(payload).await
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            self.inner.recv().await
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.inner.close().await
        }
        fn close_now(&self) {
            self.closed_now.store(true, Ordering::Release);
        }
        fn peer_label(&self) -> String {
            self.inner.peer_label()
        }
        async fn unlock_large_frames(&self) -> Result<(), TransportError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.started.notify_waiters();
            self.release.notified().await;
            Ok(())
        }
    }

    let kp = NoiseKeypair::generate().expect("kp");
    let pub_key = kp.public_base64();
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let closed_now = Arc::new(AtomicBool::new(false));
    let s_raw: Box<dyn Channel> = Box::new(UnlockSpyChannel {
        inner: MemChannel {
            tx: b_tx,
            rx: Mutex::new(b_rx),
            label: "spy",
        },
        calls: Arc::clone(&calls),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        closed_now: Arc::clone(&closed_now),
    });
    let c_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: a_tx,
        rx: Mutex::new(a_rx),
        label: "c",
    });
    let (_client, server) = tokio::join!(
        handshake_pinned_initiator(c_raw, require_pinned_pub_key(Some(&pub_key)).expect("key")),
        handshake_responder(s_raw, &kp)
    );
    let server = Arc::new(server.expect("server"));

    // 并发两次调用 unlock_large_frames 必须单飞，仅发起一次底层解锁。
    let s1 = Arc::clone(&server);
    let s2 = Arc::clone(&server);
    let t1 = tokio::spawn(async move { s1.unlock_large_frames().await });
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("unlock started");
    let t2 = tokio::spawn(async move { s2.unlock_large_frames().await });
    tokio::task::yield_now().await;
    release.notify_waiters();
    t1.await.expect("t1").expect("unlock 1");
    t2.await.expect("t2").expect("unlock 2");
    assert_eq!(calls.load(Ordering::Acquire), 1);

    // 发起方即使初始已放行大帧解码，也必须把首次 unlock_large_frames 转发到底层解除读限额。
    let client_calls = Arc::new(AtomicUsize::new(0));
    let client_started = Arc::new(Notify::new());
    let client_release = Arc::new(Notify::new());
    let (ca_tx, ca_rx) = mpsc::unbounded_channel();
    let (cb_tx, cb_rx) = mpsc::unbounded_channel();
    let c_counting: Box<dyn Channel> = Box::new(UnlockSpyChannel {
        inner: MemChannel {
            tx: ca_tx,
            rx: Mutex::new(cb_rx),
            label: "c-count",
        },
        calls: Arc::clone(&client_calls),
        started: Arc::clone(&client_started),
        release: Arc::clone(&client_release),
        closed_now: Arc::new(AtomicBool::new(false)),
    });
    let s_plain: Box<dyn Channel> = Box::new(MemChannel {
        tx: cb_tx,
        rx: Mutex::new(ca_rx),
        label: "s-plain",
    });
    let (c_res, _s_res) = tokio::join!(
        handshake_pinned_initiator(
            c_counting,
            require_pinned_pub_key(Some(&pub_key)).expect("key")
        ),
        handshake_responder(s_plain, &kp)
    );
    let client_ch = Arc::new(c_res.expect("client"));
    let c1 = Arc::clone(&client_ch);
    let ct1 = tokio::spawn(async move { c1.unlock_large_frames().await });
    tokio::time::timeout(Duration::from_secs(1), client_started.notified())
        .await
        .expect("client unlock started");
    client_release.notify_waiters();
    ct1.await.expect("ct1").expect("client unlock 1");
    client_ch
        .unlock_large_frames()
        .await
        .expect("client unlock 2");
    assert_eq!(client_calls.load(Ordering::Acquire), 1);

    // 置毒/关闭后再调用 unlock_large_frames 必须返回 Closed，不得触发底层解锁。
    server.close().await.expect("close");
    assert!(matches!(
        server.unlock_large_frames().await,
        Err(TransportError::Closed)
    ));
    assert_eq!(calls.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn cancelled_send_closes_inner_and_wakes_concurrent_recv() {
    struct BlockSendChannel {
        send_started: Arc<Notify>,
        closed_tx: watch::Sender<bool>,
    }

    #[async_trait]
    impl Channel for BlockSendChannel {
        async fn send(&self, _payload: Vec<u8>) -> Result<(), TransportError> {
            self.send_started.notify_waiters();
            std::future::pending::<()>().await;
            Ok(())
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            let mut rx = self.closed_tx.subscribe();
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    return Ok(None);
                }
            }
            Err(TransportError::Closed)
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed_tx.send_replace(true);
            Ok(())
        }
        fn close_now(&self) {
            self.closed_tx.send_replace(true);
        }
        fn peer_label(&self) -> String {
            "block".into()
        }
    }

    let kp = NoiseKeypair::generate().expect("kp");
    let pub_key = kp.public_base64();
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let c_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: a_tx,
        rx: Mutex::new(a_rx),
        label: "c",
    });
    let s_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: b_tx,
        rx: Mutex::new(b_rx),
        label: "s",
    });
    let (_client, server) = tokio::join!(
        handshake_pinned_initiator(c_raw, require_pinned_pub_key(Some(&pub_key)).expect("key")),
        handshake_responder(s_raw, &kp)
    );
    let mut server = server.expect("server");
    let send_started = Arc::new(Notify::new());
    let (closed_tx, _closed_rx) = watch::channel(false);
    server.inner = Box::new(BlockSendChannel {
        send_started: Arc::clone(&send_started),
        closed_tx: closed_tx.clone(),
    });
    let server = Arc::new(server);

    let recv_srv = Arc::clone(&server);
    let recv_task = tokio::spawn(async move { recv_srv.recv().await });
    {
        let mut send_fut = Box::pin(server.send(b"boom".to_vec()));
        tokio::select! {
            biased;
            _ = send_started.notified() => {}
            _ = &mut send_fut => panic!("send 不应完成"),
        }
        drop(send_fut);
    }
    assert!(server.is_poisoned());
    assert!(*closed_tx.borrow(), "取消发送必须同步触发底层 close_now");
    let recv_res = tokio::time::timeout(Duration::from_secs(1), recv_task)
        .await
        .expect("并发 recv 必须被立即唤醒")
        .expect("join");
    assert!(matches!(recv_res, Err(TransportError::Closed)));
}
