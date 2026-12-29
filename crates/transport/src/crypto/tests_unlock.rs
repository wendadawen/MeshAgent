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

#[tokio::test]
async fn v4_legacy_json_and_v5_codec_interop_delivers_protocol_mismatch_both_ways() {
    use super::{EncodedFrame, HANDSHAKE_BUF_LEN, NoiseCipher, noise_builder};
    use crate::codec::CODEC_RAW;

    let kp = NoiseKeypair::generate().expect("kp");
    let cli_kp = NoiseKeypair::generate().expect("cli kp");
    let pub_key = kp.public_base64();

    // 1. v4 客户端（无编码头纯 JSON）-> v5 服务端：服务端收到纯 JSON Hello，回发 Rejected 亦无编码头。
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let c_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: a_tx,
        rx: Mutex::new(a_rx),
        label: "v4-client",
    });
    let s_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: b_tx,
        rx: Mutex::new(b_rx),
        label: "v5-server",
    });
    let ((c_raw_after, c_cipher), s_res) = tokio::join!(
        async {
            let mut st = noise_builder()
                .expect("builder")
                .local_private_key(&cli_kp.private)
                .build_initiator()
                .expect("init");
            let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
            let n1 = st.write_message(&[], &mut buf).expect("m1");
            c_raw.send(buf[..n1].to_vec()).await.expect("send m1");
            let m2 = c_raw.recv().await.expect("r2").expect("m2");
            st.read_message(&m2, &mut buf).expect("read m2");
            let n3 = st.write_message(&[], &mut buf).expect("m3");
            c_raw.send(buf[..n3].to_vec()).await.expect("send m3");
            let cipher = NoiseCipher::new(st.into_stateless_transport_mode().expect("transport"));
            (c_raw, cipher)
        },
        handshake_responder(s_raw, &kp)
    );
    let server = s_res.expect("v5 server");
    let v4_hello = br#"{"frame":"hello","protocol_version":4}"#;
    let (sealed_hello, _) = c_cipher
        .seal_frame(&EncodedFrame::LegacyJson(v4_hello.to_vec()), 0)
        .expect("seal v4 hello");
    c_raw_after.send(sealed_hello).await.expect("send v4 hello");
    assert_eq!(
        server.recv().await.expect("recv v4 hello").as_deref(),
        Some(v4_hello.as_slice())
    );
    let rejected =
        r#"{"frame":"rejected","error":{"code":"protocol_mismatch","message":"Hub 5，Link 4"}}"#
            .as_bytes();
    server
        .send(rejected.to_vec())
        .await
        .expect("send v4 rejected");
    let wire_reply = c_raw_after.recv().await.expect("r").expect("reply");
    let (dec_reply, _) = c_cipher.open(&wire_reply, 0, 4096).expect("open reply");
    assert_eq!(
        &dec_reply.buf[dec_reply.offset..],
        rejected,
        "回发给 v4 客户端的 Rejected 绝不得带 0x00 编码头"
    );
    // 旧版纯 JSON 会话严禁解锁大帧，且非首帧再次发来 0x7b 必须被拒绝。
    assert!(
        matches!(
            server.unlock_large_frames().await,
            Err(TransportError::Codec(_))
        ),
        "legacy_json_peer 会话不得允许解锁大帧"
    );
    let (second_legacy, _) = c_cipher
        .seal_frame(
            &EncodedFrame::LegacyJson(br#"{"frame":"heartbeat","ts":1}"#.to_vec()),
            1,
        )
        .expect("seal second legacy");
    c_raw_after
        .send(second_legacy)
        .await
        .expect("send second legacy");
    let second_err = server
        .recv()
        .await
        .expect_err("legacy_json_peer 会话非首帧 0x7b 必须拒绝");
    assert!(second_err.to_string().contains("未知传输帧编码标记: 0x7b"));

    // 2. v5 客户端（带 0x00 编码头）-> v4 服务端（回发纯 JSON Rejected）：客户端必须正确接收并解析 ProtocolMismatch。
    let (a2_tx, b2_rx) = mpsc::unbounded_channel();
    let (b2_tx, a2_rx) = mpsc::unbounded_channel();
    let c2_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: a2_tx,
        rx: Mutex::new(a2_rx),
        label: "v5-client",
    });
    let s2_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: b2_tx,
        rx: Mutex::new(b2_rx),
        label: "v4-server",
    });
    let (c2_res, (s2_raw_after, s2_cipher)) = tokio::join!(
        handshake_pinned_initiator(c2_raw, require_pinned_pub_key(Some(&pub_key)).expect("key")),
        async {
            let mut st = noise_builder()
                .expect("builder")
                .local_private_key(&kp.private)
                .build_responder()
                .expect("resp");
            let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
            let m1 = s2_raw.recv().await.expect("r1").expect("m1");
            st.read_message(&m1, &mut buf).expect("read m1");
            let n2 = st.write_message(&[], &mut buf).expect("m2");
            s2_raw.send(buf[..n2].to_vec()).await.expect("send m2");
            let m3 = s2_raw.recv().await.expect("r3").expect("m3");
            st.read_message(&m3, &mut buf).expect("read m3");
            let cipher = NoiseCipher::new(st.into_stateless_transport_mode().expect("transport"));
            (s2_raw, cipher)
        }
    );
    let client = c2_res.expect("v5 client");
    client
        .send(br#"{"frame":"hello","protocol_version":5}"#.to_vec())
        .await
        .expect("v5 send hello");
    let got_wire = s2_raw_after.recv().await.expect("r").expect("hello wire");
    let (dec_hello, _) = s2_cipher.open(&got_wire, 0, 4096).expect("open hello");
    assert_eq!(dec_hello.buf[dec_hello.offset], CODEC_RAW);
    let v4_rejected = br#"{"frame":"rejected","error":{"code":"protocol_mismatch","message":"handshake invalid"}}"#;
    let (sealed_rej, _) = s2_cipher
        .seal_frame(&EncodedFrame::LegacyJson(v4_rejected.to_vec()), 0)
        .expect("seal v4 rejected");
    s2_raw_after.send(sealed_rej).await.expect("send v4 rej");
    assert_eq!(
        client.recv().await.expect("recv v4 rejected").as_deref(),
        Some(v4_rejected.as_slice())
    );

    // 3. 正常 v5 会话完成首帧后（nonce > 0），再收到 0x7b 必须依然按未知编码头拒绝。
    let (a3_tx, b3_rx) = mpsc::unbounded_channel();
    let (b3_tx, a3_rx) = mpsc::unbounded_channel();
    let c3_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: a3_tx,
        rx: Mutex::new(a3_rx),
        label: "c3",
    });
    let s3_raw: Box<dyn Channel> = Box::new(MemChannel {
        tx: b3_tx,
        rx: Mutex::new(b3_rx),
        label: "s3",
    });
    let ((c3_raw_after, c3_cipher), s3_res) = tokio::join!(
        async {
            let mut st = noise_builder()
                .expect("builder")
                .local_private_key(&cli_kp.private)
                .build_initiator()
                .expect("init");
            let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
            let n1 = st.write_message(&[], &mut buf).expect("m1");
            c3_raw.send(buf[..n1].to_vec()).await.expect("send m1");
            let m2 = c3_raw.recv().await.expect("r2").expect("m2");
            st.read_message(&m2, &mut buf).expect("read m2");
            let n3 = st.write_message(&[], &mut buf).expect("m3");
            c3_raw.send(buf[..n3].to_vec()).await.expect("send m3");
            let cipher = NoiseCipher::new(st.into_stateless_transport_mode().expect("transport"));
            (c3_raw, cipher)
        },
        handshake_responder(s3_raw, &kp)
    );
    let s3 = s3_res.expect("s3");
    let (first, next_n) = c3_cipher
        .seal_frame(&EncodedFrame::Raw(b"{\"frame\":\"hello\"}".to_vec()), 0)
        .expect("seal first");
    c3_raw_after.send(first).await.expect("send first");
    assert!(s3.recv().await.expect("first ok").is_some());
    let (bad_second, _) = c3_cipher
        .seal_frame(&EncodedFrame::LegacyJson(b"{}".to_vec()), next_n)
        .expect("seal bad second");
    c3_raw_after.send(bad_second).await.expect("send second");
    let err = s3.recv().await.expect_err("非首帧 0x7b 必须被拒绝");
    assert!(err.to_string().contains("未知传输帧编码标记: 0x7b"));
}
