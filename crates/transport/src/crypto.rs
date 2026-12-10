//! Noise XX 端到端加密通道（`Noise_XX_25519_ChaChaPoly_BLAKE2s`）。
//!
//! - 3 步 XX 握手完成双向密钥协商与 Hub 静态公钥校验，严格拒绝所有 Curve25519 低阶点与全零 DH 共享密钥。
//! - 支持大帧自动分片（单帧上限 32 MiB），每片含结束标记并受 AEAD 完整性保护。
//! - 发送与接收使用独立 nonce 与独立门控锁；任一异常或发送取消均永久置毒并关闭底层通道，杜绝 nonce 失步或回绕。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use snow::params::{CipherChoice, DHChoice, HashChoice, NoiseParams};
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::types::{Cipher, Dh, Hash, Random};
use snow::{Builder, StatelessTransportState};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::traits::{Channel, TransportError};

const NOISE_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const NOISE_KEY_LEN: usize = 32;
const NOISE_TAG_LEN: usize = 16;
const HANDSHAKE_BUF_LEN: usize = 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 每片明文上限（留足 1 字节分片标记与 16 字节 AEAD 认证标签，严守 Noise 65535 上限）。
const CHUNK_PLAIN_MAX: usize = 60 * 1024;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNKS: usize = MAX_FRAME_BYTES.div_ceil(CHUNK_PLAIN_MAX) + 1;
const CHUNK_OVERHEAD: usize = 2 + 1 + NOISE_TAG_LEN;
const MAX_CIPHER_FRAME_BYTES: usize = MAX_FRAME_BYTES + MAX_CHUNKS * CHUNK_OVERHEAD;
const FLAG_MORE: u8 = 0x00;
const FLAG_FINAL: u8 = 0x01;
/// Noise 规范保留 `u64::MAX` 不可用；提前终止会话并拒绝回绕，杜绝同密钥 nonce 复用。
const MAX_NOISE_NONCE: u64 = u64::MAX - 1;

/// 严格 DH 包装器：依据 RFC 7748 §6.1 以常量时间拒绝全零共享密钥（拦截所有 12 个 Curve25519 低阶点）。
struct StrictDh {
    inner: Box<dyn Dh>,
}

impl Dh for StrictDh {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn pub_len(&self) -> usize {
        self.inner.pub_len()
    }
    fn priv_len(&self) -> usize {
        self.inner.priv_len()
    }
    fn set(&mut self, privkey: &[u8]) {
        self.inner.set(privkey);
    }
    fn generate(&mut self, rng: &mut dyn Random) {
        self.inner.generate(rng);
    }
    fn pubkey(&self) -> &[u8] {
        self.inner.pubkey()
    }
    fn privkey(&self) -> &[u8] {
        self.inner.privkey()
    }
    fn dh(&self, pubkey: &[u8], out: &mut [u8]) -> Result<(), snow::Error> {
        self.inner.dh(pubkey, out)?;
        let len = self.inner.pub_len().min(out.len());
        let acc = out[..len].iter().fold(0u8, |a, &b| a | b);
        if acc == 0 {
            return Err(snow::Error::Dh);
        }
        Ok(())
    }
}

struct StrictCryptoResolver;

impl CryptoResolver for StrictCryptoResolver {
    fn resolve_rng(&self) -> Option<Box<dyn Random>> {
        DefaultResolver.resolve_rng()
    }
    fn resolve_dh(&self, choice: &DHChoice) -> Option<Box<dyn Dh>> {
        DefaultResolver
            .resolve_dh(choice)
            .map(|inner| Box::new(StrictDh { inner }) as Box<dyn Dh>)
    }
    fn resolve_hash(&self, choice: &HashChoice) -> Option<Box<dyn Hash>> {
        DefaultResolver.resolve_hash(choice)
    }
    fn resolve_cipher(&self, choice: &CipherChoice) -> Option<Box<dyn Cipher>> {
        DefaultResolver.resolve_cipher(choice)
    }
}

fn noise_builder() -> Result<Builder<'static>, TransportError> {
    Ok(Builder::with_resolver(
        noise_params()?,
        Box::new(StrictCryptoResolver),
    ))
}

/// Curve25519 静态密钥对（Hub 持久化于 `secrets/noise.key`，Link 按连接或设备持有）。
#[derive(Clone)]
pub struct NoiseKeypair {
    private: Zeroizing<Vec<u8>>,
    public: Vec<u8>,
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
        let kp = noise_builder()?
            .generate_keypair()
            .map_err(|e| TransportError::Codec(format!("生成 Noise 密钥对失败: {e}")))?;
        Ok(Self {
            private: Zeroizing::new(kp.private),
            public: kp.public,
        })
    }

    /// 从 Base64 编码的 32 字节私钥恢复完整密钥对（自动推导公钥）。
    pub fn from_private_base64(encoded: &str) -> Result<Self, TransportError> {
        let private = Zeroizing::new(
            STANDARD
                .decode(encoded.trim())
                .map_err(|e| TransportError::Codec(format!("解析 Noise 私钥 Base64 失败: {e}")))?,
        );
        if private.len() != NOISE_KEY_LEN {
            return Err(TransportError::Codec(format!(
                "Noise 私钥长度非法: 期望 {NOISE_KEY_LEN} 字节，实际 {} 字节",
                private.len()
            )));
        }
        let mut dh = StrictCryptoResolver
            .resolve_dh(&DHChoice::Curve25519)
            .ok_or_else(|| TransportError::Codec("缺少 Curve25519 算法实现".into()))?;
        dh.set(&private);
        let public = dh.pubkey().to_vec();
        Ok(Self { private, public })
    }

    /// 导出 Base64 私钥用于安全持久化（返回 `Zeroizing<String>`，释放时自动覆写清零）。
    pub fn private_base64(&self) -> Zeroizing<String> {
        Zeroizing::new(STANDARD.encode(self.private.as_slice()))
    }

    /// 导出 Base64 公钥用于配对码与公钥钉扎校验。
    pub fn public_base64(&self) -> String {
        STANDARD.encode(&self.public)
    }
}

/// 解析 Base64 编码的 32 字节 Hub 静态公钥（拒绝非规范编码与全部低阶弱公钥）。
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
    // 拒绝非规范 Curve25519 u 坐标（最高位为 1 或 u >= 2^255 - 19），防止钉扎校验出现歧义。
    let non_canonical = (bytes[31] & 0x80) != 0
        || (bytes[31] == 0x7f && bytes[1..31].iter().all(|&b| b == 0xff) && bytes[0] >= 0xed);
    if non_canonical {
        return Err(TransportError::Codec(
            "拒绝非规范编码的 Curve25519 公钥".into(),
        ));
    }
    let mut dh = StrictCryptoResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| TransportError::Codec("缺少 Curve25519 算法实现".into()))?;
    dh.set(&[9u8; NOISE_KEY_LEN]);
    let mut probe = Zeroizing::new([0u8; NOISE_KEY_LEN]);
    dh.dh(&bytes, probe.as_mut_slice())
        .map_err(|_| TransportError::Codec("拒绝低阶或无效的 Curve25519 公钥".into()))?;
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
        let cur_nonce = self.send_nonce.load(Ordering::Relaxed);
        let next_nonce = cur_nonce
            .checked_add(chunk_count as u64)
            .filter(|&n| n <= MAX_NOISE_NONCE)
            .ok_or(TransportError::Closed)?;

        let max_plain = plaintext.len().min(CHUNK_PLAIN_MAX);
        let mut out = Vec::with_capacity(plaintext.len() + chunk_count * (2 + 1 + NOISE_TAG_LEN));
        let mut plain_buf = Zeroizing::new(Vec::with_capacity(max_plain + 1));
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

            let nonce = cur_nonce + idx as u64;
            let len = self
                .state
                .write_message(nonce, &plain_buf, &mut cipher_buf)
                .map_err(|e| TransportError::Codec(format!("Noise 加密失败: {e}")))?;
            let len_u16 = u16::try_from(len)
                .map_err(|_| TransportError::Codec("加密分片长度超出 u16".into()))?;
            out.extend_from_slice(&len_u16.to_be_bytes());
            out.extend_from_slice(&cipher_buf[..len]);
        }
        self.send_nonce.store(next_nonce, Ordering::Release);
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
        let mut plain_buf = Zeroizing::new(vec![0u8; buf_cap]);
        let mut finished = false;
        let mut next_nonce = self.recv_nonce.load(Ordering::Relaxed);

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
            if next_nonce >= MAX_NOISE_NONCE {
                return Err(TransportError::Closed);
            }
            let nonce = next_nonce;
            next_nonce += 1;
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
        self.recv_nonce.store(next_nonce, Ordering::Release);
        Ok(out)
    }
}

/// 包装任意底层 `Channel` 与 `NoiseCipher` 的端到端加密通道。
pub struct EncryptedChannel {
    inner: Box<dyn Channel>,
    cipher: NoiseCipher,
    send_gate: Mutex<()>,
    recv_gate: Mutex<()>,
    poisoned: AtomicBool,
}

struct PoisonOnDrop<'a> {
    flag: &'a AtomicBool,
    armed: bool,
}

impl Drop for PoisonOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

#[async_trait]
impl Channel for EncryptedChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        // 在加密与置毒前先校验帧大小，避免误伤健康会话。
        if payload.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Codec(format!(
                "待加密帧超出大小上限（{} > {MAX_FRAME_BYTES}）",
                payload.len()
            )));
        }
        let _guard = self.send_gate.lock().await;
        if self.poisoned.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let mut poison = PoisonOnDrop {
            flag: &self.poisoned,
            armed: true,
        };
        let sealed = self.cipher.seal(&payload)?;
        if let Err(err) = self.inner.send(sealed).await {
            let _ = self.inner.close().await;
            return Err(err);
        }
        poison.armed = false;
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let _guard = self.recv_gate.lock().await;
        if self.poisoned.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        match self.inner.recv().await {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => {
                if self.poisoned.load(Ordering::Acquire) {
                    let _ = self.inner.close().await;
                    return Err(TransportError::Closed);
                }
                match self.cipher.open(&bytes) {
                    Ok(plain) => Ok(Some(plain)),
                    Err(err) => {
                        self.poisoned.store(true, Ordering::Release);
                        let _ = self.inner.close().await;
                        Err(err)
                    }
                }
            }
            Err(err) => {
                self.poisoned.store(true, Ordering::Release);
                let _ = self.inner.close().await;
                Err(err)
            }
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.poisoned.store(true, Ordering::Release);
        self.inner.close().await
    }

    fn peer_label(&self) -> String {
        self.inner.peer_label()
    }

    fn unlock_large_frames(&self) {
        self.inner.unlock_large_frames();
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
    let mut state = noise_builder()?
        .local_private_key(&local_keypair.private)
        .build_initiator()
        .map_err(|e| TransportError::Codec(format!("构建 Noise 发起方失败: {e}")))?;

    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
    let n = state
        .write_message(&[], &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 1 步失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await?;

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
        poisoned: AtomicBool::new(false),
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
    let mut state = noise_builder()?
        .local_private_key(&local_keypair.private)
        .build_responder()
        .map_err(|e| TransportError::Codec(format!("构建 Noise 响应方失败: {e}")))?;

    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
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

    let n = state
        .write_message(&[], &mut buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 2 步发送失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await?;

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
        poisoned: AtomicBool::new(false),
    })
}

fn noise_params() -> Result<NoiseParams, TransportError> {
    NOISE_PATTERN
        .parse()
        .map_err(|e| TransportError::Codec(format!("解析 Noise 参数失败: {e}")))
}

#[cfg(test)]
#[path = "crypto_tests.rs"]
mod tests;
