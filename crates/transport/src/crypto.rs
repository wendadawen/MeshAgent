//! Noise XX 端到端加密通道（`Noise_XX_25519_ChaChaPoly_BLAKE2s`）。
//!
//! - 3 步 XX 握手完成双向密钥协商与 Hub 静态公钥校验，中继节点无法窥探或篡改任何明文。
//! - 支持大帧自动分片（单帧上限 32 MiB），每片含结束标记并受 AEAD 完整性保护。
//! - 发送与接收使用独立 nonce 与独立门控锁，保持全双工收发互不阻塞。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use snow::params::{DHChoice, NoiseParams};
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::{Builder, StatelessTransportState};
use tokio::sync::Mutex;

use crate::traits::{Channel, TransportError};

const NOISE_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const NOISE_KEY_LEN: usize = 32;
const NOISE_TAG_LEN: usize = 16;
const HANDSHAKE_BUF_LEN: usize = 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 每片明文上限（留足 1 字节分片标记与 16 字节 AEAD 认证标签，严守 Noise 65535 上限）。
const CHUNK_PLAIN_MAX: usize = 60 * 1024;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 正常大帧所需最大分片数（预留 1 片余量），防止攻击者塞入数百万个空分片饿死工作线程。
const MAX_CHUNKS: usize = MAX_FRAME_BYTES.div_ceil(CHUNK_PLAIN_MAX) + 1;
const CHUNK_OVERHEAD: usize = 2 + 1 + NOISE_TAG_LEN;
const MAX_CIPHER_FRAME_BYTES: usize = MAX_FRAME_BYTES + MAX_CHUNKS * CHUNK_OVERHEAD;
const FLAG_MORE: u8 = 0x00;
const FLAG_FINAL: u8 = 0x01;

/// Curve25519 静态密钥对（Hub 持久化于 SQLite，Link 按连接或设备持有）。
#[derive(Clone)]
pub struct NoiseKeypair {
    private: Vec<u8>,
    public: Vec<u8>,
}

impl Drop for NoiseKeypair {
    fn drop(&mut self) {
        self.private.fill(0);
    }
}

impl std::fmt::Debug for NoiseKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseKeypair")
            .field("public", &self.public_base64())
            .finish_non_exhaustive()
    }
}

impl NoiseKeypair {
    /// 生成新的随机 Curve25519 静态密钥对。
    pub fn generate() -> Result<Self, TransportError> {
        let params = noise_params()?;
        let kp = Builder::new(params)
            .generate_keypair()
            .map_err(|e| TransportError::Codec(format!("生成 Noise 密钥对失败: {e}")))?;
        Ok(Self {
            private: kp.private,
            public: kp.public,
        })
    }

    /// 从 Base64 编码的 32 字节私钥恢复完整密钥对（自动推导公钥）。
    pub fn from_private_base64(encoded: &str) -> Result<Self, TransportError> {
        let private = STANDARD
            .decode(encoded.trim())
            .map_err(|e| TransportError::Codec(format!("解析 Noise 私钥 Base64 失败: {e}")))?;
        if private.len() != NOISE_KEY_LEN {
            return Err(TransportError::Codec(format!(
                "Noise 私钥长度非法: 期望 {NOISE_KEY_LEN} 字节，实际 {} 字节",
                private.len()
            )));
        }
        let mut dh = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .ok_or_else(|| TransportError::Codec("缺少 Curve25519 算法实现".into()))?;
        dh.set(&private);
        let public = dh.pubkey().to_vec();
        Ok(Self { private, public })
    }

    /// 导出 Base64 私钥用于安全持久化。
    pub fn private_base64(&self) -> String {
        STANDARD.encode(&self.private)
    }

    /// 导出 Base64 公钥用于配对码与公钥钉扎校验。
    pub fn public_base64(&self) -> String {
        STANDARD.encode(&self.public)
    }
}

/// 解析 Base64 编码的 32 字节 Hub 静态公钥。
pub fn decode_public_key(encoded: &str) -> Result<Vec<u8>, TransportError> {
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|e| TransportError::Codec(format!("解析 Hub 公钥失败: {e}")))?;
    if bytes.len() != NOISE_KEY_LEN {
        return Err(TransportError::Codec(format!(
            "Hub 公钥长度非法: 期望 {NOISE_KEY_LEN} 字节，实际 {} 字节",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Noise 会话帧加解密器（透明支持任意长度大帧分片）。
struct NoiseCipher {
    state: StatelessTransportState,
    send_nonce: AtomicU64,
    recv_nonce: AtomicU64,
}

impl NoiseCipher {
    fn new(state: StatelessTransportState) -> Self {
        Self {
            state,
            send_nonce: AtomicU64::new(0),
            recv_nonce: AtomicU64::new(0),
        }
    }

    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, TransportError> {
        if plaintext.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Codec(format!(
                "待加密帧超出大小上限（{} > {MAX_FRAME_BYTES}）",
                plaintext.len()
            )));
        }
        let chunk_count = plaintext.len().div_ceil(CHUNK_PLAIN_MAX).max(1);
        let max_plain = plaintext.len().min(CHUNK_PLAIN_MAX);
        let mut out = Vec::with_capacity(plaintext.len() + chunk_count * (2 + 1 + NOISE_TAG_LEN));
        let mut plain_buf = Vec::with_capacity(max_plain + 1);
        let mut cipher_buf = vec![0u8; max_plain + 1 + NOISE_TAG_LEN];

        for idx in 0..chunk_count {
            let start = idx * CHUNK_PLAIN_MAX;
            let end = (start + CHUNK_PLAIN_MAX).min(plaintext.len());
            let flag = if idx + 1 == chunk_count {
                FLAG_FINAL
            } else {
                FLAG_MORE
            };
            plain_buf.clear();
            plain_buf.push(flag);
            plain_buf.extend_from_slice(&plaintext[start..end]);

            let nonce = self.send_nonce.fetch_add(1, Ordering::Relaxed);
            let len = self
                .state
                .write_message(nonce, &plain_buf, &mut cipher_buf)
                .map_err(|e| TransportError::Codec(format!("Noise 加密失败: {e}")))?;
            let len_u16 = u16::try_from(len)
                .map_err(|_| TransportError::Codec("加密分片长度超出 u16".into()))?;
            out.extend_from_slice(&len_u16.to_be_bytes());
            out.extend_from_slice(&cipher_buf[..len]);
        }
        Ok(out)
    }

    fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, TransportError> {
        if ciphertext.len() > MAX_CIPHER_FRAME_BYTES {
            return Err(TransportError::Codec("密文帧超出大小上限".into()));
        }
        let mut cursor = 0usize;
        let mut chunks = 0usize;
        let mut out = Vec::new();
        let buf_cap = ciphertext.len().min(CHUNK_PLAIN_MAX + 1 + NOISE_TAG_LEN);
        let mut plain_buf = vec![0u8; buf_cap];
        let mut finished = false;

        while cursor < ciphertext.len() {
            if finished {
                return Err(TransportError::Codec("密文帧末尾存在多余字节".into()));
            }
            chunks += 1;
            if chunks > MAX_CHUNKS {
                return Err(TransportError::Codec("密文分片数量超出上限".into()));
            }
            if cursor + 2 > ciphertext.len() {
                return Err(TransportError::Codec("密文分片长度头不完整".into()));
            }
            let chunk_len =
                u16::from_be_bytes([ciphertext[cursor], ciphertext[cursor + 1]]) as usize;
            cursor += 2;
            if chunk_len == 0
                || chunk_len > CHUNK_PLAIN_MAX + 1 + NOISE_TAG_LEN
                || cursor + chunk_len > ciphertext.len()
            {
                return Err(TransportError::Codec("密文分片体不完整".into()));
            }
            let nonce = self.recv_nonce.fetch_add(1, Ordering::Relaxed);
            let plain_len = self
                .state
                .read_message(
                    nonce,
                    &ciphertext[cursor..cursor + chunk_len],
                    &mut plain_buf,
                )
                .map_err(|e| TransportError::Codec(format!("Noise 解密或验签失败: {e}")))?;
            cursor += chunk_len;
            if plain_len == 0 {
                return Err(TransportError::Codec("解密分片缺少标记位".into()));
            }
            match plain_buf[0] {
                FLAG_MORE => {
                    if plain_len <= 1 {
                        return Err(TransportError::Codec("非终结密文分片不允许为空".into()));
                    }
                }
                FLAG_FINAL => finished = true,
                other => {
                    return Err(TransportError::Codec(format!("未知密文分片标记: {other}")));
                }
            }
            let data = &plain_buf[1..plain_len];
            if out.len() + data.len() > MAX_FRAME_BYTES {
                return Err(TransportError::Codec("解密后消息超出大小上限".into()));
            }
            out.extend_from_slice(data);
        }

        if !finished {
            return Err(TransportError::Codec("密文帧不完整或被截断".into()));
        }
        Ok(out)
    }
}

/// 包装任意底层 `Channel` 与 `NoiseCipher` 的端到端加密通道。
pub struct EncryptedChannel {
    inner: Box<dyn Channel>,
    cipher: NoiseCipher,
    send_gate: Mutex<()>,
    recv_gate: Mutex<()>,
}

#[async_trait]
impl Channel for EncryptedChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        // 串行化加密与底层发送，保证对端按严格递增 nonce 收到分片，同时不阻塞 recv。
        let _guard = self.send_gate.lock().await;
        let sealed = self.cipher.seal(&payload)?;
        self.inner.send(sealed).await
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let _guard = self.recv_gate.lock().await;
        match self.inner.recv().await? {
            None => Ok(None),
            Some(bytes) => self.cipher.open(&bytes).map(Some),
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.inner.close().await
    }

    fn peer_label(&self) -> String {
        self.inner.peer_label()
    }
}

/// 校验必须存在的 Hub 静态公钥指纹，并解析验证格式（局域网与 WSS 拨号共用）。
pub(crate) fn require_pinned_pub_key(
    expected_pub_key: Option<&str>,
) -> Result<&str, TransportError> {
    let key = expected_pub_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            TransportError::PublicKeyMismatch("缺少 Hub 公钥指纹，拒绝建立未钉扎的加密通道".into())
        })?;
    decode_public_key(key)?;
    Ok(key)
}

/// 客户端（发起方）按固定或临时密钥对执行带公钥钉扎的 Noise XX 握手。
pub(crate) async fn handshake_pinned_initiator(
    inner: Box<dyn Channel>,
    keypair: Option<&NoiseKeypair>,
    pinned_pub_key: &str,
) -> Result<Box<dyn Channel>, TransportError> {
    let kp = match keypair {
        Some(kp) => kp.clone(),
        None => NoiseKeypair::generate()?,
    };
    let enc = handshake_initiator(inner, &kp, Some(pinned_pub_key)).await?;
    Ok(Box::new(enc))
}

/// 客户端（发起方）执行 Noise XX 三步握手，并校验 Hub 静态公钥（若指定）。
pub async fn handshake_initiator(
    inner: Box<dyn Channel>,
    local_keypair: &NoiseKeypair,
    expected_remote_pub_b64: Option<&str>,
) -> Result<EncryptedChannel, TransportError> {
    let expected_remote = expected_remote_pub_b64.map(decode_public_key).transpose()?;
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        run_initiator(inner, local_keypair, expected_remote.as_deref()),
    )
    .await
    .map_err(|_| TransportError::Connect("Noise XX 握手超时".into()))?
}

async fn run_initiator(
    inner: Box<dyn Channel>,
    local_keypair: &NoiseKeypair,
    expected_remote: Option<&[u8]>,
) -> Result<EncryptedChannel, TransportError> {
    let mut state = Builder::new(noise_params()?)
        .local_private_key(&local_keypair.private)
        .build_initiator()
        .map_err(|e| TransportError::Codec(format!("构建 Noise 发起方失败: {e}")))?;

    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
    // 步骤 1: -> e
    let n = state
        .write_message(&[], &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 1 步失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await?;

    // 步骤 2: <- e, ee, s, es
    let msg2 = inner
        .recv()
        .await?
        .ok_or_else(|| TransportError::Connect("Noise 握手期间对端断开".into()))?;
    if msg2.len() > HANDSHAKE_BUF_LEN {
        return Err(TransportError::Codec("Noise 握手第 2 步帧超出上限".into()));
    }
    state
        .read_message(&msg2, &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 2 步失败: {e}")))?;

    let remote_static = state
        .get_remote_static()
        .ok_or_else(|| TransportError::Codec("未能获取 Hub 静态公钥".into()))?
        .to_vec();
    if let Some(expected) = expected_remote
        && remote_static.as_slice() != expected
    {
        let _ = inner.close().await;
        return Err(TransportError::PublicKeyMismatch(
            "Hub 公钥指纹不匹配，疑似中间人或已重置，请重新配对".into(),
        ));
    }

    // 步骤 3: -> s, se
    let n = state
        .write_message(&[], &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 3 步失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await?;

    let transport = state
        .into_stateless_transport_mode()
        .map_err(|e| TransportError::Codec(format!("进入 Noise 传输态失败: {e}")))?;
    Ok(EncryptedChannel {
        inner,
        cipher: NoiseCipher::new(transport),
        send_gate: Mutex::new(()),
        recv_gate: Mutex::new(()),
    })
}

/// 服务端（响应方）执行 Noise XX 三步握手。
pub async fn handshake_responder(
    inner: Box<dyn Channel>,
    local_keypair: &NoiseKeypair,
) -> Result<EncryptedChannel, TransportError> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, run_responder(inner, local_keypair))
        .await
        .map_err(|_| TransportError::Connect("Noise XX 握手超时".into()))?
}

async fn run_responder(
    inner: Box<dyn Channel>,
    local_keypair: &NoiseKeypair,
) -> Result<EncryptedChannel, TransportError> {
    let mut state = Builder::new(noise_params()?)
        .local_private_key(&local_keypair.private)
        .build_responder()
        .map_err(|e| TransportError::Codec(format!("构建 Noise 响应方失败: {e}")))?;

    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
    // 步骤 1: <- e
    let msg1 = inner
        .recv()
        .await?
        .ok_or_else(|| TransportError::Connect("Noise 握手第 1 步前断开".into()))?;
    if msg1.len() > HANDSHAKE_BUF_LEN {
        return Err(TransportError::Codec("Noise 握手第 1 步帧超出上限".into()));
    }
    state
        .read_message(&msg1, &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 1 步读取失败: {e}")))?;

    // 步骤 2: -> e, ee, s, es
    let n = state
        .write_message(&[], &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 2 步发送失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await?;

    // 步骤 3: <- s, se
    let msg3 = inner
        .recv()
        .await?
        .ok_or_else(|| TransportError::Connect("Noise 握手第 3 步前断开".into()))?;
    if msg3.len() > HANDSHAKE_BUF_LEN {
        return Err(TransportError::Codec("Noise 握手第 3 步帧超出上限".into()));
    }
    state
        .read_message(&msg3, &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 3 步读取失败: {e}")))?;

    let transport = state
        .into_stateless_transport_mode()
        .map_err(|e| TransportError::Codec(format!("进入 Noise 传输态失败: {e}")))?;
    Ok(EncryptedChannel {
        inner,
        cipher: NoiseCipher::new(transport),
        send_gate: Mutex::new(()),
        recv_gate: Mutex::new(()),
    })
}

fn noise_params() -> Result<NoiseParams, TransportError> {
    NOISE_PATTERN
        .parse()
        .map_err(|e| TransportError::Codec(format!("解析 Noise 参数失败: {e}")))
}

#[cfg(test)]
mod tests {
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

    #[tokio::test]
    async fn noise_xx_roundtrip_small_empty_and_large_multichunk() {
        let hub_kp = NoiseKeypair::generate().expect("hub kp");
        let link_kp = NoiseKeypair::generate().expect("link kp");
        let hub_pub = hub_kp.public_base64();
        let (c_raw, s_raw) = mem_pair();

        let (client, server) = tokio::join!(
            handshake_initiator(c_raw, &link_kp, Some(&hub_pub)),
            handshake_responder(s_raw, &hub_kp)
        );
        let client = client.expect("client handshake");
        let server = server.expect("server handshake");

        // 空帧、短帧、跨多片 256KB 大帧（模拟 Base64 图片）均应精确往返
        let payloads = vec![
            Vec::new(),
            b"hello noise xx".to_vec(),
            vec![0xAB; 256 * 1024 + 17],
        ];
        for p in payloads {
            client.send(p.clone()).await.expect("send");
            let got = server.recv().await.expect("recv").expect("some");
            assert_eq!(got, p);
        }
    }

    #[tokio::test]
    async fn wrong_expected_hub_pub_key_is_rejected() {
        let hub_kp = NoiseKeypair::generate().expect("hub kp");
        let fake_kp = NoiseKeypair::generate().expect("fake kp");
        let link_kp = NoiseKeypair::generate().expect("link kp");
        let (c_raw, s_raw) = mem_pair();

        let fake_pub = fake_kp.public_base64();
        let (client, _server) = tokio::join!(
            handshake_initiator(c_raw, &link_kp, Some(&fake_pub)),
            handshake_responder(s_raw, &hub_kp)
        );
        let err = match client {
            Err(e) => e,
            Ok(_) => panic!("公钥不匹配必须拒绝连接"),
        };
        assert!(matches!(err, TransportError::PublicKeyMismatch(_)));
    }
}
