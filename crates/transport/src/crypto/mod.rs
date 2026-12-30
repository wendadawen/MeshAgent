//! Noise XX 端到端加密通道（`Noise_XX_25519_ChaChaPoly_BLAKE2s`）。
//!
//! - 3 步 XX 握手完成双向密钥协商与 Hub 静态公钥校验，严格拒绝所有 Curve25519 低阶点与全零 DH 共享密钥。
//! - 支持大帧自动分片（单帧上限 32 MiB），每片含结束标记并受 AEAD 完整性保护；预认证期同时收紧密文长度上限。
//! - 发送与接收使用独立 nonce 与独立门控锁；任一异常或发送取消均永久置毒并关闭底层通道，杜绝 nonce 失步或回绕。

mod dh;
mod handshake;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_unlock;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use snow::{HandshakeState, StatelessTransportState};
use tokio::sync::{Mutex, watch};
use zeroize::Zeroizing;

use crate::codec::{
    DecodeStep, EncodedFrame, FrameCompressor, FrameDecompressor, PRE_AUTH_DECODE_LIMIT,
    PendingDecodeHandle, encode_frame_async, start_decode_frame,
};
use crate::traits::{Channel, TransportError};

use dh::{curve25519_dh, noise_builder};
pub(crate) use handshake::{
    handshake_pinned_initiator, handshake_responder, require_pinned_pub_key,
};

const NOISE_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const NOISE_KEY_LEN: usize = 32;
const NOISE_TAG_LEN: usize = 16;
const HANDSHAKE_BUF_LEN: usize = 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 每片明文上限（留足 1 字节分片标记与 16 字节 AEAD 认证标签，严守 Noise 65535 上限）。
const CHUNK_PLAIN_MAX: usize = 60 * 1024;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const CHUNK_OVERHEAD: usize = 2 + 1 + NOISE_TAG_LEN;
const FLAG_MORE: u8 = 0x00;
const FLAG_FINAL: u8 = 0x01;
/// Noise 规范保留 `u64::MAX` 不可用；提前终止会话并拒绝回绕，杜绝同密钥 nonce 复用。
const MAX_NOISE_NONCE: u64 = u64::MAX - 1;

/// 按当前允许的业务明文上限计算 `(加编码头明文上限, 最大分片数, 密文总长度上限)`。
const fn cipher_limits(max_plain_bytes: usize) -> (usize, usize, usize) {
    let max_sealed_plain = max_plain_bytes.saturating_add(1);
    let max_chunks = max_sealed_plain.div_ceil(CHUNK_PLAIN_MAX);
    let max_chunks = if max_chunks == 0 { 1 } else { max_chunks };
    let max_cipher = max_sealed_plain.saturating_add(max_chunks.saturating_mul(CHUNK_OVERHEAD));
    (max_sealed_plain, max_chunks, max_cipher)
}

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

/// 解密后的明文帧缓冲及起始偏移（单分片帧通过 `offset = 1` 跳过分片标记，避免整帧前移拷贝）。
struct DecryptedFrame {
    buf: Vec<u8>,
    offset: usize,
}

/// Noise 会话帧加解密器（透明支持任意长度大帧分片；nonce 由外层通道互斥锁串行管理）。
struct NoiseCipher {
    state: StatelessTransportState,
}

impl NoiseCipher {
    fn new(state: StatelessTransportState) -> Self {
        Self { state }
    }

    fn seal_frame(
        &self,
        frame: &EncodedFrame,
        cur_nonce: u64,
    ) -> Result<(Vec<u8>, u64), TransportError> {
        let tag = frame.tag();
        let body = frame.body();
        let tag_len = usize::from(tag.is_some());
        let total_plain_len = tag_len + body.len();
        let chunk_count = total_plain_len.div_ceil(CHUNK_PLAIN_MAX).max(1);
        let next_nonce = cur_nonce
            .checked_add(chunk_count as u64)
            .filter(|&n| n <= MAX_NOISE_NONCE)
            .ok_or(TransportError::Closed)?;

        let max_plain = total_plain_len.min(CHUNK_PLAIN_MAX);
        let mut out = Vec::with_capacity(total_plain_len + chunk_count * CHUNK_OVERHEAD);
        let mut plain_buf = Zeroizing::new(Vec::with_capacity(max_plain + 1));
        let mut body_cursor = 0usize;

        for idx in 0..chunk_count {
            let flag = if idx + 1 == chunk_count {
                FLAG_FINAL
            } else {
                FLAG_MORE
            };
            plain_buf.clear();
            plain_buf.push(flag);
            let data_cap = if idx == 0 {
                if let Some(t) = tag {
                    plain_buf.push(t);
                    CHUNK_PLAIN_MAX - 1
                } else {
                    CHUNK_PLAIN_MAX
                }
            } else {
                CHUNK_PLAIN_MAX
            };
            let take = (body.len() - body_cursor).min(data_cap);
            plain_buf.extend_from_slice(&body[body_cursor..body_cursor + take]);
            body_cursor += take;

            let nonce = cur_nonce + idx as u64;
            let expected_len = plain_buf.len() + NOISE_TAG_LEN;
            let len_u16 = u16::try_from(expected_len)
                .map_err(|_| TransportError::Codec("加密分片长度超出 u16".into()))?;
            out.extend_from_slice(&len_u16.to_be_bytes());
            let body_start = out.len();
            out.resize(body_start + expected_len, 0);
            let written = self
                .state
                .write_message(nonce, &plain_buf, &mut out[body_start..])
                .map_err(|e| TransportError::Codec(format!("Noise 加密失败: {e}")))?;
            if written != expected_len {
                out.truncate(body_start + written);
                let actual_u16 = u16::try_from(written)
                    .map_err(|_| TransportError::Codec("加密分片长度超出 u16".into()))?;
                out[body_start - 2..body_start].copy_from_slice(&actual_u16.to_be_bytes());
            }
        }
        Ok((out, next_nonce))
    }

    fn open(
        &self,
        ciphertext: &[u8],
        mut next_nonce: u64,
        max_plain_bytes: usize,
    ) -> Result<(DecryptedFrame, u64), TransportError> {
        let (max_sealed_plain, max_chunks, max_cipher) = cipher_limits(max_plain_bytes);
        if ciphertext.len() > max_cipher {
            return Err(TransportError::Codec("密文帧超出大小上限".into()));
        }
        let mut cursor = 0usize;
        let mut chunks = 0usize;
        let est_cap = ciphertext
            .len()
            .saturating_sub(2 + NOISE_TAG_LEN)
            .min(max_sealed_plain.saturating_add(1));
        let mut out = Zeroizing::new(Vec::with_capacity(est_cap));
        let mut finished = false;

        while cursor < ciphertext.len() {
            if finished {
                return Err(TransportError::Codec("密文帧末尾存在多余字节".into()));
            }
            chunks += 1;
            if chunks > max_chunks {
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

            let write_start = out.len();
            let max_chunk_plain = chunk_len.saturating_sub(NOISE_TAG_LEN);
            out.resize(write_start + max_chunk_plain, 0);
            let plain_len = self
                .state
                .read_message(
                    nonce,
                    &ciphertext[cursor..cursor + chunk_len],
                    &mut out[write_start..],
                )
                .map_err(|e| TransportError::Codec(format!("Noise 解密或验签失败: {e}")))?;
            cursor += chunk_len;
            if plain_len == 0 {
                return Err(TransportError::Codec("解密分片缺少标记位".into()));
            }
            match out[write_start] {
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
            let data_len = plain_len - 1;
            if write_start + data_len > max_sealed_plain {
                return Err(TransportError::Codec("解密后消息超出大小上限".into()));
            }
            // 单分片快速路径：保留前导标记位并通过 offset=1 交付解码层，免去整片前移。
            if chunks == 1 && finished && cursor == ciphertext.len() {
                out.truncate(plain_len);
                return Ok((
                    DecryptedFrame {
                        buf: std::mem::take(&mut *out),
                        offset: 1,
                    },
                    next_nonce,
                ));
            }
            out.copy_within(write_start + 1..write_start + plain_len, write_start);
            out.truncate(write_start + data_len);
        }

        if !finished {
            return Err(TransportError::Codec("密文帧不完整或被截断".into()));
        }
        Ok((
            DecryptedFrame {
                buf: std::mem::take(&mut *out),
                offset: 0,
            },
            next_nonce,
        ))
    }
}

/// 接收端门控状态：将解密 nonce、复用解压器与在途 `spawn_blocking` 句柄合一，
/// 确保 `recv()` 在 `tokio::select!` 中被任意取消后仍可无缝接续同一解压任务，杜绝丢帧与乱序。
struct RecvGateState {
    nonce: u64,
    decompressor: Option<FrameDecompressor>,
    pending_decode: Option<PendingDecodeHandle>,
}

impl RecvGateState {
    fn new() -> Self {
        Self {
            nonce: 0,
            decompressor: Some(FrameDecompressor::new()),
            pending_decode: None,
        }
    }

    async fn finish_pending(&mut self) -> Option<Result<Vec<u8>, TransportError>> {
        // 仅通过可变引用等待句柄，不在就绪前 `take()`，保证取消后句柄完好保留。
        let res = match self.pending_decode.as_mut() {
            Some(handle) => handle.await,
            None => return None,
        };
        self.pending_decode = None;
        match res {
            Ok((dec, decoded)) => {
                self.decompressor = Some(dec);
                Some(decoded)
            }
            Err(err) => Some(Err(TransportError::Codec(format!(
                "Zstd 解压任务异常中止: {err}"
            )))),
        }
    }
}

/// 包装任意底层 `Channel` 与 `NoiseCipher` 的端到端加密通道（含加密前 Zstd 明文帧压缩与上下文复用）。
pub(crate) struct EncryptedChannel {
    inner: Box<dyn Channel>,
    cipher: NoiseCipher,
    compressor: Arc<Mutex<FrameCompressor>>,
    send_gate: Mutex<u64>,
    recv_gate: Mutex<RecvGateState>,
    unlock_gate: Mutex<()>,
    inner_unlocked: AtomicBool,
    large_frames_unlocked: AtomicBool,
    /// 首帧识别到旧版 v4 纯 JSON（`0x7b`）后置位，确保回发的 `Rejected`（`ProtocolMismatch`）同样不插编码头。
    legacy_json_peer: AtomicBool,
    poisoned_tx: watch::Sender<bool>,
}

impl EncryptedChannel {
    fn from_handshake(
        inner: Box<dyn Channel>,
        state: HandshakeState,
        large_frames_unlocked: bool,
    ) -> Result<Self, TransportError> {
        let transport = state
            .into_stateless_transport_mode()
            .map_err(|e| TransportError::Codec(format!("进入 Noise 传输态失败: {e}")))?;
        Ok(Self {
            inner,
            cipher: NoiseCipher::new(transport),
            compressor: Arc::new(Mutex::new(FrameCompressor::new())),
            send_gate: Mutex::new(0),
            recv_gate: Mutex::new(RecvGateState::new()),
            unlock_gate: Mutex::new(()),
            inner_unlocked: AtomicBool::new(false),
            large_frames_unlocked: AtomicBool::new(large_frames_unlocked),
            legacy_json_peer: AtomicBool::new(false),
            poisoned_tx: watch::Sender::new(false),
        })
    }

    fn is_poisoned(&self) -> bool {
        *self.poisoned_tx.borrow()
    }

    fn mark_poisoned(&self) {
        self.poisoned_tx.send_replace(true);
        self.inner.close_now();
    }

    async fn poison_and_close<T>(&self, err: TransportError) -> Result<T, TransportError> {
        self.poisoned_tx.send_replace(true);
        let _ = self.inner.close().await;
        self.inner.close_now();
        Err(err)
    }
}

struct PoisonOnDrop<'a> {
    poisoned_tx: &'a watch::Sender<bool>,
    inner: &'a dyn Channel,
    armed: bool,
}

impl Drop for PoisonOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.poisoned_tx.send_replace(true);
            self.inner.close_now();
        }
    }
}

#[async_trait]
impl Channel for EncryptedChannel {
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError> {
        if self.is_poisoned() {
            return Err(TransportError::Closed);
        }
        // 在拿锁、加密与置毒前先校验上限并完成 Zstd 压缩，避免阻塞发送门控锁或误伤健康会话。
        let encoded = if self.legacy_json_peer.load(Ordering::Acquire) {
            if payload.len() > PRE_AUTH_DECODE_LIMIT {
                return Err(TransportError::Codec(format!(
                    "旧版纯 JSON 帧超出预认证大小上限（{} > {PRE_AUTH_DECODE_LIMIT}）",
                    payload.len()
                )));
            }
            EncodedFrame::LegacyJson(payload)
        } else {
            encode_frame_async(&self.compressor, payload, MAX_FRAME_BYTES).await?
        };
        let mut send_nonce = self.send_gate.lock().await;
        if self.is_poisoned() {
            return Err(TransportError::Closed);
        }
        let mut poison = PoisonOnDrop {
            poisoned_tx: &self.poisoned_tx,
            inner: &*self.inner,
            armed: true,
        };
        let (sealed, next_nonce) = match self.cipher.seal_frame(&encoded, *send_nonce) {
            Ok(pair) => pair,
            Err(err) => return self.poison_and_close(err).await,
        };
        *send_nonce = next_nonce;
        if let Err(err) = self.inner.send(sealed).await {
            return self.poison_and_close(err).await;
        }
        poison.armed = false;
        Ok(())
    }

    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut poisoned_rx = self.poisoned_tx.subscribe();
        if *poisoned_rx.borrow() {
            return Err(TransportError::Closed);
        }
        let mut gate = self.recv_gate.lock().await;
        if *poisoned_rx.borrow() {
            return Err(TransportError::Closed);
        }
        if let Some(decoded) = gate.finish_pending().await {
            return match decoded {
                Ok(plain) => Ok(Some(plain)),
                Err(err) => self.poison_and_close(err).await,
            };
        }
        let recv_res = tokio::select! {
            biased;
            _ = poisoned_rx.changed() => {
                let _ = self.inner.close().await;
                return Err(TransportError::Closed);
            }
            res = self.inner.recv() => res,
        };
        let is_first_frame = gate.nonce == 0;
        let (decrypted, limit) = match recv_res {
            Ok(None) => return Ok(None),
            Ok(Some(bytes)) => {
                if self.is_poisoned() {
                    return self.poison_and_close(TransportError::Closed).await;
                }
                let limit = if self.large_frames_unlocked.load(Ordering::Acquire) {
                    MAX_FRAME_BYTES
                } else {
                    PRE_AUTH_DECODE_LIMIT
                };
                match self.cipher.open(&bytes, gate.nonce, limit) {
                    Ok((plain, next_nonce)) => {
                        gate.nonce = next_nonce;
                        (plain, limit)
                    }
                    Err(err) => return self.poison_and_close(err).await,
                }
            }
            Err(err) => return self.poison_and_close(err).await,
        };
        // 仅首帧允许旧版 v4 纯 JSON（0x7b）；非首帧严禁无编码头直通。
        let decoded = match start_decode_frame(
            &mut gate.decompressor,
            decrypted.buf,
            decrypted.offset,
            limit,
            is_first_frame,
        ) {
            DecodeStep::Ready(res) => res,
            DecodeStep::ReadyLegacyJson(plain) => {
                self.legacy_json_peer.store(true, Ordering::Release);
                Ok(plain)
            }
            DecodeStep::Offloaded(handle) => {
                gate.pending_decode = Some(handle);
                match gate.finish_pending().await {
                    Some(res) => res,
                    None => Err(TransportError::Codec("缺少在途 Zstd 解压任务".into())),
                }
            }
        };
        match decoded {
            Ok(plain) => Ok(Some(plain)),
            Err(err) => self.poison_and_close(err).await,
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.poisoned_tx.send_replace(true);
        self.inner.close().await
    }

    fn close_now(&self) {
        self.mark_poisoned();
    }

    fn peer_label(&self) -> String {
        self.inner.peer_label()
    }

    async fn unlock_large_frames(&self) -> Result<(), TransportError> {
        if self.is_poisoned() {
            return Err(TransportError::Closed);
        }
        if self.legacy_json_peer.load(Ordering::Acquire) {
            return Err(TransportError::Codec(
                "旧版纯 JSON 会话仅允许下发 ProtocolMismatch，拒绝解锁大帧".into(),
            ));
        }
        if self.inner_unlocked.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.unlock_gate.lock().await;
        if self.is_poisoned() {
            return Err(TransportError::Closed);
        }
        if self.legacy_json_peer.load(Ordering::Acquire) {
            return Err(TransportError::Codec(
                "旧版纯 JSON 会话仅允许下发 ProtocolMismatch，拒绝解锁大帧".into(),
            ));
        }
        if self.inner_unlocked.load(Ordering::Acquire) {
            return Ok(());
        }
        self.inner.unlock_large_frames().await?;
        if self.is_poisoned() {
            return Err(TransportError::Closed);
        }
        self.inner_unlocked.store(true, Ordering::Release);
        self.large_frames_unlocked.store(true, Ordering::Release);
        Ok(())
    }

    fn last_write_progress(&self) -> Option<tokio::time::Instant> {
        self.inner.last_write_progress()
    }

    fn last_read_progress(&self) -> Option<tokio::time::Instant> {
        self.inner.last_read_progress()
    }
}
