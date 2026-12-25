//! Noise XX 密码学与低阶公钥防御单元测试。

use super::*;
use tokio::sync::mpsc;

struct MemChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    label: &'static str,
}

fn mem_pair() -> (Box<dyn Channel>, Box<dyn Channel>) {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    (
        Box::new(MemChannel {
            tx: a_tx,
            rx: Mutex::new(a_rx),
            label: "a",
        }),
        Box::new(MemChannel {
            tx: b_tx,
            rx: Mutex::new(b_rx),
            label: "b",
        }),
    )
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
    let (c_raw, s_raw) = mem_pair();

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
    let (c_raw, s_raw) = mem_pair();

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
}

#[tokio::test]
async fn wrong_expected_hub_pub_key_is_rejected() {
    let hub_kp = NoiseKeypair::generate().expect("hub kp");
    let fake_kp = NoiseKeypair::generate().expect("fake kp");
    let (c_raw, s_raw) = mem_pair();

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
