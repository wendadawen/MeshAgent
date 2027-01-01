//! Noise XX 三步握手与严格 Curve25519 DH（发起方与响应方共享分步读写辅助）。

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use snow::params::{CipherChoice, DHChoice, HashChoice, NoiseParams};
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::types::{Cipher, Dh, Hash, Random};
use snow::{Builder, HandshakeState};
use zeroize::Zeroizing;

use super::{EncryptedChannel, HANDSHAKE_BUF_LEN, HANDSHAKE_TIMEOUT, NOISE_KEY_LEN, NOISE_PATTERN};
use crate::traits::{Channel, TransportError};

fn decode_key32(encoded: &str, label: &str) -> Result<Vec<u8>, TransportError> {
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|e| TransportError::Codec(format!("解析 {label} 失败: {e}")))?;
    if bytes.len() != NOISE_KEY_LEN {
        return Err(TransportError::Codec(format!(
            "{label} 长度非法: 期望 {NOISE_KEY_LEN} 字节，实际 {} 字节",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Curve25519 静态密钥对（Hub 持久化于 `secrets/noise.key`，Link 按连接或设备持有）。
#[derive(Clone)]
pub struct NoiseKeypair {
    pub(super) private: Zeroizing<Vec<u8>>,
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
        let private = Zeroizing::new(decode_key32(encoded, "Noise 私钥")?);
        let mut dh = curve25519_dh()?;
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
    let bytes = decode_key32(encoded, "Hub 公钥")?;
    // 拒绝非规范 Curve25519 u 坐标（最高位为 1 或 u >= 2^255 - 19），防止钉扎校验出现歧义。
    let non_canonical = (bytes[31] & 0x80) != 0
        || (bytes[31] == 0x7f && bytes[1..31].iter().all(|&b| b == 0xff) && bytes[0] >= 0xed);
    if non_canonical {
        return Err(TransportError::Codec(
            "拒绝非规范编码的 Curve25519 公钥".into(),
        ));
    }
    let mut dh = curve25519_dh()?;
    dh.set(&[9u8; NOISE_KEY_LEN]);
    let mut probe = Zeroizing::new([0u8; NOISE_KEY_LEN]);
    dh.dh(&bytes, probe.as_mut_slice())
        .map_err(|_| TransportError::Codec("拒绝低阶或无效的 Curve25519 公钥".into()))?;
    Ok(bytes)
}

/// 严格 DH 包装器：依据 RFC 7748 §6.1 以无分支按位或累计拒绝全零共享密钥（拦截所有 12 个 Curve25519 低阶点）。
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

pub(super) fn noise_builder() -> Result<Builder<'static>, TransportError> {
    let params: NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| TransportError::Codec(format!("解析 Noise 参数失败: {e}")))?;
    Ok(Builder::with_resolver(
        params,
        Box::new(StrictCryptoResolver),
    ))
}

pub(super) fn curve25519_dh() -> Result<Box<dyn Dh>, TransportError> {
    StrictCryptoResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| TransportError::Codec("缺少 Curve25519 算法实现".into()))
}

/// 校验必须存在的 Hub 静态公钥指纹，并解析验证格式（局域网与 WSS 拨号共用）。
pub(crate) fn require_pinned_pub_key(
    expected_pub_key: Option<&str>,
) -> Result<Vec<u8>, TransportError> {
    let key = expected_pub_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            TransportError::PublicKeyMismatch("缺少 Hub 公钥指纹，拒绝建立未钉扎的加密通道".into())
        })?;
    decode_public_key(key)
}

/// 客户端（发起方）按临时密钥对执行带公钥钉扎的 Noise XX 握手。
pub(crate) async fn handshake_pinned_initiator(
    inner: Box<dyn Channel>,
    pinned_pub_key: Vec<u8>,
) -> Result<Box<dyn Channel>, TransportError> {
    let kp = NoiseKeypair::generate()?;
    let enc = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        run_initiator(inner, &kp, &pinned_pub_key),
    )
    .await
    .map_err(|_| TransportError::Connect("Noise XX 握手超时".into()))??;
    Ok(Box::new(enc))
}

async fn send_handshake_step(
    inner: &dyn Channel,
    state: &mut HandshakeState,
    buf: &mut [u8],
    step: u8,
) -> Result<(), TransportError> {
    let n = state
        .write_message(&[], buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 {step} 步发送失败: {e}")))?;
    inner.send(buf[..n].to_vec()).await
}

async fn recv_handshake_step(
    inner: &dyn Channel,
    state: &mut HandshakeState,
    buf: &mut [u8],
    step: u8,
) -> Result<(), TransportError> {
    let msg = inner
        .recv()
        .await?
        .ok_or_else(|| TransportError::Connect(format!("Noise 握手第 {step} 步前断开")))?;
    if msg.len() > HANDSHAKE_BUF_LEN {
        return Err(TransportError::Codec(format!(
            "Noise 握手第 {step} 步帧超出上限"
        )));
    }
    let n = state
        .read_message(&msg, buf)
        .map_err(|e| TransportError::Codec(format!("Noise 握手第 {step} 步读取失败: {e}")))?;
    if n != 0 {
        return Err(TransportError::Codec(format!(
            "Noise 握手第 {step} 步包含未预期的附加载荷（{n} 字节）"
        )));
    }
    Ok(())
}

async fn run_initiator(
    inner: Box<dyn Channel>,
    local_keypair: &NoiseKeypair,
    expected_remote: &[u8],
) -> Result<EncryptedChannel, TransportError> {
    let mut state = noise_builder()?
        .local_private_key(&local_keypair.private)
        .build_initiator()
        .map_err(|e| TransportError::Codec(format!("构建 Noise 发起方失败: {e}")))?;
    let mut buf = vec![0u8; HANDSHAKE_BUF_LEN];
    send_handshake_step(&*inner, &mut state, &mut buf, 1).await?;
    recv_handshake_step(&*inner, &mut state, &mut buf, 2).await?;
    let remote_static = state
        .get_remote_static()
        .ok_or_else(|| TransportError::Codec("未能获取 Hub 静态公钥".into()))?;
    if remote_static != expected_remote {
        let _ = inner.close().await;
        return Err(TransportError::PublicKeyMismatch(
            "Hub 公钥指纹不匹配，疑似中间人或已重置，请重新配对".into(),
        ));
    }
    send_handshake_step(&*inner, &mut state, &mut buf, 3).await?;
    EncryptedChannel::from_handshake(inner, state, true)
}

/// 服务端（响应方）执行 Noise XX 三步握手。
pub(crate) async fn handshake_responder(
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
    recv_handshake_step(&*inner, &mut state, &mut buf, 1).await?;
    send_handshake_step(&*inner, &mut state, &mut buf, 2).await?;
    recv_handshake_step(&*inner, &mut state, &mut buf, 3).await?;
    EncryptedChannel::from_handshake(inner, state, false)
}
