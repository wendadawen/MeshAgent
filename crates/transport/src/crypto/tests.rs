//! Noise XX 密码学、低阶公钥与预认证密文上限防御单元测试。

use std::sync::Arc;

use tokio::sync::mpsc;

use super::*;

struct MemChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    label: &'static str,
    closed: Arc<AtomicBool>,
}

struct MemPair {
    client: Box<dyn Channel>,
    server: Box<dyn Channel>,
    server_closed: Arc<AtomicBool>,
}

fn mem_pair() -> MemPair {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let a_closed = Arc::new(AtomicBool::new(false));
    let b_closed = Arc::new(AtomicBool::new(false));
    MemPair {
        client: Box::new(MemChannel {
            tx: a_tx,
            rx: Mutex::new(a_rx),
            label: "a",
            closed: a_closed,
        }),
        server: Box::new(MemChannel {
            tx: b_tx,
            rx: Mutex::new(b_rx),
            label: "b",
            closed: Arc::clone(&b_closed),
        }),
        server_closed: b_closed,
    }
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
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
    fn peer_label(&self) -> String {
        self.label.into()
    }
}

#[test]
fn keypair_private_roundtrip_derives_same_public_key() {
    let kp = NoiseKeypair::generate().expect("generate");
    let restored = NoiseKeypair::from_private_base64(&kp.private_base64()).expect("restore");
    assert_eq!(kp.public_base64(), restored.public_base64());
}

#[test]
fn decode_public_key_rejects_curve25519_low_order_points() {
    let mut non_canonical_zero = [0u8; 32];
    non_canonical_zero[31] = 0x80;
    let mut order_one = [0u8; 32];
    order_one[0] = 1;
    let low_order_points: &[[u8; 32]] = &[
        [0u8; 32],
        non_canonical_zero,
        order_one,
        // RFC 7748 order-8 point u = 0xe0eb7a7c...
        [
            0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f,
            0xc4, 0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16,
            0x5f, 0x49, 0xb8, 0x00,
        ],
    ];
    for pt in low_order_points {
        let b64 = STANDARD.encode(pt);
        assert!(
            decode_public_key(&b64).is_err(),
            "必须拒绝 Curve25519 低阶点 {b64}"
        );
    }
    // 校验非规范编码（最高位为 1，以及 u >= 2^255 - 19）必须被拒绝
    let valid_kp = NoiseKeypair::generate().expect("kp");
    let mut high_bit = STANDARD.decode(valid_kp.public_base64()).expect("b64");
    high_bit[31] |= 0x80;
    assert!(decode_public_key(&STANDARD.encode(&high_bit)).is_err());
    let mut prime_p = [0xffu8; 32];
    prime_p[0] = 0xed;
    prime_p[31] = 0x7f;
    assert!(decode_public_key(&STANDARD.encode(prime_p)).is_err());
}

#[tokio::test]
async fn noise_xx_roundtrip_small_empty_and_large_multichunk() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        ..
    } = mem_pair();

    let (client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let client = client.expect("client handshake");
    let server = server.expect("server handshake");
    server
        .unlock_large_frames()
        .await
        .expect("unlock large frames");

    let mut random_large = vec![0u8; 140 * 1024 + 13];
    let mut rng: u64 = 0x1234_5678_9abc_def0;
    for b in &mut random_large {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    let payloads = vec![
        Vec::new(),
        b"hello noise xx".to_vec(),
        vec![0xAB; 256 * 1024 + 17],
        random_large,
    ];
    for p in payloads {
        client.send(p.clone()).await.expect("send");
        let got = server.recv().await.expect("recv").expect("some");
        assert_eq!(got, p);
    }
}

#[tokio::test]
async fn server_rejects_compressed_frame_above_pre_auth_limit_before_unlock() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        server_closed: s_closed,
    } = mem_pair();

    let (client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let client = client.expect("client handshake");
    let server = server.expect("server handshake");

    // 未调 unlock_large_frames 前，高压缩率 256 KiB 帧虽密文仅几十字节，解压仍必须受 64 KiB 硬限拦截。
    client
        .send(vec![0x42; 256 * 1024])
        .await
        .expect("send bomb");
    let err = server.recv().await.expect_err("未认证大解压帧必须被拒");
    assert!(matches!(err, TransportError::Codec(_)));
    assert!(s_closed.load(Ordering::Acquire));
}

#[tokio::test]
async fn pre_auth_open_rejects_oversized_ciphertext_before_decrypting() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        server_closed: s_closed,
    } = mem_pair();

    let (client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let client = client.expect("client handshake");
    let server = server.expect("server handshake");

    // 不可压缩 80 KiB 随机数据经 Noise 加密后密文超过预认证 64 KiB 密文上限，
    // 即使底层通道没有 LimitedStream，NoiseCipher::open 也必须在解密前直接拦截并置毒关闭。
    let mut state: u64 = 0xfeed_face_caf0_1234;
    let mut incompressible = vec![0u8; 80 * 1024];
    for b in &mut incompressible {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (state >> 56) as u8;
    }
    client.send(incompressible).await.expect("send large");
    let err = server
        .recv()
        .await
        .expect_err("预认证超限密文必须在解密前拦截");
    assert!(err.to_string().contains("密文帧超出大小上限"));
    assert!(s_closed.load(Ordering::Acquire));
}

#[tokio::test]
async fn seal_failure_poisons_and_closes_inner_channel() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        server_closed: s_closed,
    } = mem_pair();

    let (_client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let server = server.expect("server handshake");

    // 模拟发送 nonce 耗尽，触发 seal() 返回 Closed，验证必须立即置毒并关闭底层通道。
    *server.send_gate.lock().await = MAX_NOISE_NONCE;
    let err = server
        .send(b"after-exhaustion".to_vec())
        .await
        .expect_err("nonce 耗尽必须失败");
    assert!(matches!(err, TransportError::Closed));
    assert!(server.is_poisoned());
    assert!(s_closed.load(Ordering::Acquire));
}

#[tokio::test]
async fn wrong_expected_hub_pub_key_is_rejected() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let fake_kp = NoiseKeypair::generate().expect("fake kp");
    let MemPair {
        client: c_raw,
        server: s_raw,
        ..
    } = mem_pair();

    let fake_pub = fake_kp.public_base64();
    let (client, _server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&fake_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let err = client.err().expect("公钥不匹配必须拒绝连接");
    assert!(matches!(err, TransportError::PublicKeyMismatch(_)));
}

#[tokio::test]
async fn encrypted_channel_reuses_zstd_context_across_small_large_and_incompressible_frames() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        ..
    } = mem_pair();

    let (client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let client = client.expect("client handshake");
    let server = server.expect("server handshake");
    server.unlock_large_frames().await.expect("unlock");

    // 覆盖空帧、小帧(<512B)、中帧(4KiB)、大可压缩帧(256KiB 触发 spawn_blocking) 与大不可压缩帧(192KiB 零拷贝回落)
    let mut random_big = vec![0u8; 192 * 1024 + 5];
    let mut rng: u64 = 0xdead_beef_cafe_babe;
    for b in &mut random_big {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    let frames = vec![
        Vec::new(),
        b"ping".to_vec(),
        vec![b'J'; 4096],
        vec![b'C'; 256 * 1024 + 29],
        random_big,
        vec![b'R'; 128 * 1024 + 7],
    ];
    for frame in &frames {
        client.send(frame.clone()).await.expect("c->s send");
        let got = server.recv().await.expect("s recv").expect("some");
        assert_eq!(&got, frame);

        server.send(frame.clone()).await.expect("s->c send");
        let back = client.recv().await.expect("c recv").expect("some");
        assert_eq!(&back, frame);
    }
}

/// 在 `tokio::select!` 中反复用立即就绪分支打断 `recv()`，直到返回最终结果并返回打断次数。
async fn recv_under_repeated_cancel(
    ch: &EncryptedChannel,
) -> (Result<Option<Vec<u8>>, TransportError>, usize) {
    let mut cancellations = 0usize;
    loop {
        let interrupted = tokio::select! {
            biased;
            res = ch.recv() => return (res, cancellations),
            () = std::future::ready(()) => true,
        };
        if interrupted {
            cancellations += 1;
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn recv_is_cancel_safe_across_offloaded_zstd_frames_and_poisons_on_corrupt_frame() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        server_closed: s_closed,
    } = mem_pair();

    let (client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let client = client.expect("client handshake");
    let server = server.expect("server handshake");
    server.unlock_large_frames().await.expect("unlock");

    // 1. 连续发送 3 帧 512 KiB 可压缩 Zstd 大帧（必走 spawn_blocking），在 select! 中反复取消 recv()，
    //    验证零丢帧、零乱序且确实经历过阻塞解压中的取消与接续。
    let frames = vec![
        vec![0x11u8; 512 * 1024],
        vec![0x22u8; 512 * 1024 + 17],
        vec![0x33u8; 512 * 1024 + 31],
    ];
    for frame in &frames {
        client.send(frame.clone()).await.expect("send large zstd");
    }

    let mut total_cancels = 0usize;
    for (idx, expected) in frames.iter().enumerate() {
        let (res, cancels) = recv_under_repeated_cancel(&server).await;
        total_cancels += cancels;
        let got = res
            .expect("取消接续后的大帧解压不应失败")
            .expect("不应返回 EOF");
        assert_eq!(&got, expected, "第 {idx} 帧丢失或乱序");
    }
    assert!(
        total_cancels > 0,
        "测试应真实触发至少一次 spawn_blocking 挂起期间的 recv() 取消"
    );

    // 2. 注入 >64 KiB 损坏 Zstd 帧（必走 spawn_blocking）并在 select! 中反复取消 recv()，
    //    验证错误必然传播、置毒并关闭底层通道，后续 recv 立即返回 Closed。
    let mut corrupt_zstd = vec![0xFFu8; 96 * 1024];
    corrupt_zstd[0] = 0x28;
    corrupt_zstd[1] = 0xB5;
    corrupt_zstd[2] = 0x2F;
    corrupt_zstd[3] = 0xFD;
    let client_kp = NoiseKeypair::generate().expect("client kp");
    let MemPair {
        client: c2_raw,
        server: s2_raw,
        server_closed: s2_closed,
    } = mem_pair();
    let (c2_state, s2_res) = tokio::join!(
        async {
            let mut st = noise_builder()
                .expect("builder")
                .local_private_key(&client_kp.private)
                .build_initiator()
                .expect("init");
            let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
            let n1 = st.write_message(&[], &mut buf).expect("m1");
            c2_raw.send(buf[..n1].to_vec()).await.expect("send m1");
            let m2 = c2_raw.recv().await.expect("r2").expect("m2");
            st.read_message(&m2, &mut buf).expect("read m2");
            let n3 = st.write_message(&[], &mut buf).expect("m3");
            c2_raw.send(buf[..n3].to_vec()).await.expect("send m3");
            let cipher = NoiseCipher::new(st.into_stateless_transport_mode().expect("transport"));
            (c2_raw, cipher)
        },
        handshake_responder(s2_raw, &hub_kp)
    );
    let (c2_raw, c2_cipher) = c2_state;
    let s2 = s2_res.expect("s2 handshake");
    s2.unlock_large_frames().await.expect("unlock s2");
    let (sealed, _) = c2_cipher
        .seal_frame(&EncodedFrame::Compressed(corrupt_zstd), 0)
        .expect("seal corrupt");
    c2_raw.send(sealed).await.expect("send corrupt");

    let (err_res, _) = recv_under_repeated_cancel(&s2).await;
    assert!(
        matches!(err_res, Err(TransportError::Codec(_))),
        "损坏大 Zstd 帧在取消接续后必须报错，实际: {err_res:?}"
    );
    assert!(s2.is_poisoned(), "损坏帧解码失败必须置毒");
    assert!(
        s2_closed.load(Ordering::Acquire),
        "损坏帧解码失败必须关闭底层通道"
    );
    assert!(matches!(s2.recv().await, Err(TransportError::Closed)));
    assert!(!s_closed.load(Ordering::Acquire));
}

#[tokio::test]
async fn noise_responder_rejects_unexpected_plaintext_junk_payload_in_msg1() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let cli_kp = NoiseKeypair::generate().expect("cli kp");
    let MemPair {
        client: client_raw,
        server: server_raw,
        ..
    } = mem_pair();

    let mut initiator = noise_builder()
        .expect("builder")
        .local_private_key(&cli_kp.private)
        .build_initiator()
        .expect("initiator");
    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
    let junk = vec![0x41u8; 992];
    let n1 = initiator
        .write_message(&junk, &mut buf)
        .expect("write msg1");
    client_raw
        .send(buf[..n1].to_vec())
        .await
        .expect("send msg1");

    let err = match handshake_responder(server_raw, &hub_kp).await {
        Ok(_) => panic!("必须拒绝携带 992 字节未预期载荷的 msg1"),
        Err(e) => e,
    };
    assert!(
        matches!(err, TransportError::Codec(_)) && err.to_string().contains("未预期的附加载荷"),
        "实际错误: {err:?}"
    );
    assert!(
        client_raw.recv().await.expect("no msg2").is_none(),
        "响应方不得回复 msg2"
    );
}

#[tokio::test]
async fn recv_aborts_pending_decode_immediately_when_channel_poisoned() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let hub_pub = hub_kp.public_base64();
    let MemPair {
        client: c_raw,
        server: s_raw,
        server_closed: s_closed,
    } = mem_pair();

    let (_client, server) = tokio::join!(
        handshake_pinned_initiator(
            c_raw,
            require_pinned_pub_key(Some(&hub_pub)).expect("校验公钥")
        ),
        handshake_responder(s_raw, &hub_kp)
    );
    let server = Arc::new(server.expect("server handshake"));

    // 注入一个阻塞中的解压句柄，验证置毒/关闭必须立刻唤醒 recv() 返回 Closed 而不挂死。
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocking = tokio::task::spawn_blocking(move || {
        let _ = started_tx.send(());
        let _ = release_rx.recv();
        (FrameDecompressor::new(), Ok(b"never-returned".to_vec()))
    });
    started_rx.await.expect("blocking started");
    server.recv_gate.lock().await.pending_decode = Some(blocking);

    let recv_server = Arc::clone(&server);
    let recv_task = tokio::spawn(async move { recv_server.recv().await });
    tokio::task::yield_now().await;
    server.close_now();

    let res = tokio::time::timeout(Duration::from_secs(1), recv_task)
        .await
        .expect("置毒后 finish_pending 不得挂死 recv")
        .expect("join recv");
    assert!(matches!(res, Err(TransportError::Closed)));
    assert!(s_closed.load(Ordering::Acquire));

    let _ = release_tx.send(());
}
