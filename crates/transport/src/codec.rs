//! 传输层加密前明文帧压缩编解码（Zstd）。
//!
//! - 位于 Noise XX 端到端加密的明文侧：发送前压缩、解密后解压，密文传输依然保持零可观测明文且享受完整 AEAD 验签。
//! - 单字节编码头：`0x00` 表示未压缩原文，`0x01` 表示 Zstd 压缩帧；小帧或负增益帧零拷贝直通，零 CPU 浪费。
//! - 每条加密通道按方向懒加载并复用 `ZSTD_CCtx`（~2 MiB）与 `ZSTD_DCtx`（~128 KiB），大帧（> 64 KiB）自动转交
//!   `spawn_blocking` 执行，避免每帧重建上下文与阻塞 Tokio 工作线程。
//! - 解压强制限制 `window_log_max`（预认证 ≤ 16 即 64 KiB，鉴权后 ≤ 22 即 4 MiB）、单帧边界、无尾随字节与
//!   流式解压上限，彻底拦截 WindowLog OOM 炸弹、未声明大小炸弹与多帧拼接注入。

use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use zstd::stream::raw::{DParameter, Decoder, InBuffer, Operation, OutBuffer};

use crate::traits::TransportError;

#[cfg(test)]
pub(crate) const CODEC_RAW: u8 = 0x00;
#[cfg(not(test))]
const CODEC_RAW: u8 = 0x00;
const CODEC_ZSTD: u8 = 0x01;
/// 低于该阈值的短帧（如心跳、短指令）直接原文发送，避免压缩头与字典初始化开销。
const COMPRESS_MIN_BYTES: usize = 512;
/// 超过该阈值的大帧先做快速可压缩性探针（魔数快判 + 4 KiB 采样），避免对 32 MiB 不可压缩媒体做整帧试压与堆分配。
const COMPRESS_PROBE_THRESHOLD: usize = 16 * 1024;
const COMPRESS_PROBE_SAMPLE_BYTES: usize = 4 * 1024;
const COMPRESS_PROBE_MIN_SAVING_BYTES: usize = 128;
const COMPRESS_PROBE_MAX_OUT: usize = COMPRESS_PROBE_SAMPLE_BYTES - COMPRESS_PROBE_MIN_SAVING_BYTES;
/// 压缩后净节省不足该字节数时回落原文，避免对已高度熵编码的小块做负增益压缩。
const COMPRESS_MIN_SAVING_BYTES: usize = 32;
/// 超过该阈值的压缩或解压作业卸载到 Tokio 阻塞线程池，避免阻塞异步执行器上的其他会话。
pub(crate) const BLOCKING_OFFLOAD_BYTES: usize = 64 * 1024;
/// Zstd 默认压缩级别（兼顾 JSON/代码 4x~8x 压缩率与移动端毫秒级编解码速度）。
const ZSTD_LEVEL: i32 = 3;
/// Zstd 允许的最小与最大窗口对数（10 = 1 KiB，22 = 4 MiB，足以覆盖 level 3 的 2 MiB 窗口）。
const MIN_WINDOW_BYTES: usize = 1024;
const MAX_WINDOW_LOG: u32 = 22;

/// 未完成 Link 鉴权前的单帧解压明文上限（与底层读限额对齐，杜绝未认证压缩炸弹）。
pub(crate) const PRE_AUTH_DECODE_LIMIT: usize = 64 * 1024;

/// 按当前允许的明文上限推导 Zstd 解压窗口对数上限（预认证 64 KiB -> 16，鉴权后封顶 22 即 4 MiB）。
fn zstd_window_log_max(max_decoded_bytes: usize) -> u32 {
    max_decoded_bytes
        .clamp(MIN_WINDOW_BYTES, 1usize << MAX_WINDOW_LOG)
        .next_power_of_two()
        .trailing_zeros()
}

/// 编码结果：保留原始所有权避免无谓整帧拷贝，发送加密时直接与可选单字节编码头拼接写入密文分片。
pub(crate) enum EncodedFrame {
    /// 兼容旧版 v4 对端：无编码头纯 JSON 原文（仅在首帧识别到 `0x7b` 后回发 `Rejected` 等帧时启用）。
    LegacyJson(Vec<u8>),
    Raw(Vec<u8>),
    Compressed(Vec<u8>),
}

impl EncodedFrame {
    pub(crate) fn tag(&self) -> Option<u8> {
        match self {
            Self::LegacyJson(_) => None,
            Self::Raw(_) => Some(CODEC_RAW),
            Self::Compressed(_) => Some(CODEC_ZSTD),
        }
    }

    pub(crate) fn body(&self) -> &[u8] {
        match self {
            Self::LegacyJson(buf) | Self::Raw(buf) | Self::Compressed(buf) => buf,
        }
    }
}

/// 通过常见已压缩媒体与归档魔数 O(1) 快速跳过明显不可压缩的大负载（零堆分配）。
fn looks_already_compressed(data: &[u8]) -> bool {
    if data.len() < 12 {
        return false;
    }
    data.starts_with(b"\x89PNG\r\n\x1a\n")
        || data.starts_with(&[0xFF, 0xD8, 0xFF])
        || data.starts_with(b"GIF87a")
        || data.starts_with(b"GIF89a")
        || (data.starts_with(b"RIFF") && &data[8..12] == b"WEBP")
        || data.starts_with(b"PK\x03\x04")
        || data.starts_with(&[0x1F, 0x8B, 0x08])
        || data.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
        || data.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00])
        || (data.starts_with(b"BZh") && (b'1'..=b'9').contains(&data[3]))
        || data.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C])
        || data.starts_with(b"wOF2")
        || &data[4..8] == b"ftyp"
        || data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        || data.starts_with(b"OggS")
        || data.starts_with(b"fLaC")
}

/// 单通道可复用 Zstd 压缩上下文（按需懒初始化，小帧直通不触发 2 MiB 上下文分配）。
pub(crate) struct FrameCompressor {
    compressor: Option<zstd::bulk::Compressor<'static>>,
}

impl FrameCompressor {
    pub(crate) fn new() -> Self {
        Self { compressor: None }
    }

    /// 对待加密明文帧按收益决定是否启用 Zstd 压缩；负增益或不可压缩负载零拷贝回落原文。
    pub(crate) fn encode(
        &mut self,
        payload: Vec<u8>,
        max_plain_bytes: usize,
    ) -> Result<EncodedFrame, TransportError> {
        if payload.len() > max_plain_bytes {
            return Err(TransportError::Codec(format!(
                "待加密帧超出大小上限（{} > {max_plain_bytes}）",
                payload.len()
            )));
        }
        if payload.len() < COMPRESS_MIN_BYTES
            || (payload.len() > COMPRESS_PROBE_THRESHOLD && looks_already_compressed(&payload))
        {
            return Ok(EncodedFrame::Raw(payload));
        }
        // 目标缓冲上限直接锁定为满足净节省阈值，不可压缩帧提前触发 dstSize_tooSmall 回落原文。
        let max_useful = payload.len().saturating_sub(COMPRESS_MIN_SAVING_BYTES + 1);
        if max_useful == 0 {
            return Ok(EncodedFrame::Raw(payload));
        }
        let compressor = match &mut self.compressor {
            Some(c) => c,
            None => match zstd::bulk::Compressor::new(ZSTD_LEVEL) {
                Ok(c) => self.compressor.insert(c),
                Err(_) => return Ok(EncodedFrame::Raw(payload)),
            },
        };
        // 大帧先用栈缓冲对前 4 KiB 采样试压：无显著增益直接零分配回落原文，避免巨额堆分配与整帧试压开销。
        if payload.len() > COMPRESS_PROBE_THRESHOLD {
            let mut probe_out = [0u8; COMPRESS_PROBE_MAX_OUT];
            if compressor
                .compress_to_buffer(&payload[..COMPRESS_PROBE_SAMPLE_BYTES], &mut probe_out[..])
                .is_err()
            {
                return Ok(EncodedFrame::Raw(payload));
            }
        }
        let mut compressed = Vec::with_capacity(max_useful);
        if compressor
            .compress_to_buffer(&payload, &mut compressed)
            .is_ok()
        {
            return Ok(EncodedFrame::Compressed(compressed));
        }
        Ok(EncodedFrame::Raw(payload))
    }
}

/// 单通道可复用 Zstd 流式解压上下文（严格执行窗口上限、单帧无尾随字节与流式字节上限截断）。
pub(crate) struct FrameDecompressor {
    decoder: Option<Decoder<'static>>,
    window_log: u32,
}

impl FrameDecompressor {
    pub(crate) fn new() -> Self {
        Self {
            decoder: None,
            window_log: 0,
        }
    }

    /// 使用复用 `ZSTD_DCtx` 流式解压单帧 Zstd 数据；出错后自动重置会话，杜绝跨帧状态污染。
    pub(crate) fn decompress_zstd(
        &mut self,
        body: &[u8],
        max_decoded_bytes: usize,
    ) -> Result<Vec<u8>, TransportError> {
        if body.is_empty() {
            return Err(TransportError::Codec("Zstd 压缩帧为空".into()));
        }
        let declared = match zstd::zstd_safe::get_frame_content_size(body) {
            Ok(Some(sz)) => {
                if sz > max_decoded_bytes as u64 {
                    return Err(TransportError::Codec("解压后消息超出大小上限".into()));
                }
                usize::try_from(sz).ok()
            }
            Ok(None) | Err(_) => None,
        };

        let wlog = zstd_window_log_max(max_decoded_bytes);
        let decoder = match &mut self.decoder {
            Some(dec) => {
                dec.reinit()
                    .map_err(|e| TransportError::Codec(format!("重置 Zstd 解压器失败: {e}")))?;
                dec
            }
            None => {
                let dec = Decoder::new()
                    .map_err(|e| TransportError::Codec(format!("初始化 Zstd 解压器失败: {e}")))?;
                self.window_log = 0;
                self.decoder.insert(dec)
            }
        };
        if self.window_log != wlog {
            decoder
                .set_parameter(DParameter::WindowLogMax(wlog))
                .map_err(|e| TransportError::Codec(format!("设置 Zstd 窗口上限失败: {e}")))?;
            self.window_log = wlog;
        }

        // 限制初始预分配，避免极短恶意帧头虚报大尺寸直接触发巨额堆分配。
        let max_allowed = max_decoded_bytes.saturating_add(1);
        let max_init = body
            .len()
            .saturating_mul(4)
            .clamp(4 * 1024, 1024 * 1024)
            .min(max_allowed);
        let initial_cap = declared.map(|sz| sz.min(max_init)).unwrap_or(max_init);
        let mut out = Vec::with_capacity(initial_cap);
        let mut input = InBuffer::around(body);

        let result = loop {
            let remaining_budget = max_allowed.saturating_sub(out.len());
            if remaining_budget == 0 {
                break Err(TransportError::Codec("解压后消息超出大小上限".into()));
            }
            if out.len() == out.capacity() {
                let grow = out.len().max(4 * 1024).min(remaining_budget);
                out.reserve_exact(grow);
            }
            let prev_in = input.pos();
            let prev_out = out.len();
            let step = {
                let mut output = OutBuffer::around_pos(&mut out, prev_out);
                decoder.run(&mut input, &mut output)
            };
            match step {
                Ok(0) => {
                    if out.len() > max_decoded_bytes {
                        break Err(TransportError::Codec("解压后消息超出大小上限".into()));
                    }
                    if input.pos() < body.len() {
                        break Err(TransportError::Codec("Zstd 帧末尾存在多余字节".into()));
                    }
                    break Ok(out);
                }
                Ok(_) => {
                    if out.len() > max_decoded_bytes {
                        break Err(TransportError::Codec("解压后消息超出大小上限".into()));
                    }
                    if input.pos() == prev_in && out.len() == prev_out {
                        break Err(TransportError::Codec("Zstd 解压失败: 压缩帧不完整".into()));
                    }
                }
                Err(e) => {
                    break Err(TransportError::Codec(format!("Zstd 解压失败: {e}")));
                }
            }
        };

        if result.is_err() {
            let _ = decoder.reinit();
        }
        result
    }
}

fn should_offload_zstd_decode(body: &[u8], max_decoded_bytes: usize) -> bool {
    if body.len() > BLOCKING_OFFLOAD_BYTES {
        return true;
    }
    match zstd::zstd_safe::get_frame_content_size(body) {
        Ok(Some(declared)) => declared > BLOCKING_OFFLOAD_BYTES as u64,
        // 未声明内容大小且限额大于 64 KiB 时可能展开为大帧，卸载至阻塞线程池。
        Ok(None) => max_decoded_bytes > BLOCKING_OFFLOAD_BYTES,
        Err(_) => false,
    }
}

/// 异步编码入口：小帧（< 512B）无锁直通，大帧（> 64 KiB）经复用上下文卸载到 `spawn_blocking`。
pub(crate) async fn encode_frame_async(
    compressor: &Arc<Mutex<FrameCompressor>>,
    payload: Vec<u8>,
    max_plain_bytes: usize,
) -> Result<EncodedFrame, TransportError> {
    if payload.len() > max_plain_bytes {
        return Err(TransportError::Codec(format!(
            "待加密帧超出大小上限（{} > {max_plain_bytes}）",
            payload.len()
        )));
    }
    if payload.len() < COMPRESS_MIN_BYTES
        || (payload.len() > COMPRESS_PROBE_THRESHOLD && looks_already_compressed(&payload))
    {
        return Ok(EncodedFrame::Raw(payload));
    }
    if payload.len() > BLOCKING_OFFLOAD_BYTES {
        let mut guard = Arc::clone(compressor).lock_owned().await;
        return tokio::task::spawn_blocking(move || guard.encode(payload, max_plain_bytes))
            .await
            .map_err(|e| TransportError::Codec(format!("Zstd 压缩任务异常中止: {e}")))?;
    }
    let mut guard = compressor.lock().await;
    guard.encode(payload, max_plain_bytes)
}

/// 在途阻塞解压句柄：归还复用解压器与单帧解码结果，支持在取消后无损接续。
pub(crate) type PendingDecodeHandle =
    JoinHandle<(FrameDecompressor, Result<Vec<u8>, TransportError>)>;

/// 单帧解码分发结果：原文帧、首帧旧版纯 JSON 与小 Zstd 帧同步完成；大 Zstd 帧卸载至阻塞线程池并移交句柄。
pub(crate) enum DecodeStep {
    Ready(Result<Vec<u8>, TransportError>),
    /// 首帧识别到旧版 v4 纯 JSON（首字节 `0x7b` `'{'`），保留首字节原样返回并提示通道切入无头 JSON 回复模式。
    ReadyLegacyJson(Vec<u8>),
    Offloaded(PendingDecodeHandle),
}

/// 启动帧解码：原文帧原地去头零分配返回；`allow_legacy_json` 为真时允许首字节 `0x7b` 的旧版纯 JSON 握手帧直通；
/// 大 Zstd 帧将复用解压器移入 `spawn_blocking` 返回托管句柄，由调用方在门控锁内持久保存以保证 `tokio::select!` 取消安全。
pub(crate) fn start_decode_frame(
    decompressor: &mut Option<FrameDecompressor>,
    mut buf: Vec<u8>,
    offset: usize,
    max_decoded_bytes: usize,
    allow_legacy_json: bool,
) -> DecodeStep {
    let Some((&tag, body)) = buf.get(offset..).and_then(<[u8]>::split_first) else {
        return DecodeStep::Ready(Err(TransportError::Codec("传输帧缺少编码头".into())));
    };
    if tag == b'{' && allow_legacy_json {
        let total_len = buf.len() - offset;
        if total_len > max_decoded_bytes {
            return DecodeStep::Ready(Err(TransportError::Codec("解码后消息超出大小上限".into())));
        }
        if offset > 0 {
            buf.copy_within(offset.., 0);
            buf.truncate(total_len);
        }
        return DecodeStep::ReadyLegacyJson(buf);
    }
    match tag {
        CODEC_RAW => {
            let body_len = body.len();
            if body_len > max_decoded_bytes {
                return DecodeStep::Ready(Err(TransportError::Codec(
                    "解码后消息超出大小上限".into(),
                )));
            }
            buf.copy_within(offset + 1.., 0);
            buf.truncate(body_len);
            DecodeStep::Ready(Ok(buf))
        }
        CODEC_ZSTD => {
            if body.is_empty() {
                return DecodeStep::Ready(Err(TransportError::Codec("Zstd 压缩帧为空".into())));
            }
            if let Ok(Some(declared)) = zstd::zstd_safe::get_frame_content_size(body)
                && declared > max_decoded_bytes as u64
            {
                return DecodeStep::Ready(Err(TransportError::Codec(
                    "解压后消息超出大小上限".into(),
                )));
            }
            if should_offload_zstd_decode(body, max_decoded_bytes) {
                let mut dec = decompressor.take().unwrap_or_else(FrameDecompressor::new);
                let handle = tokio::task::spawn_blocking(move || {
                    let res = dec.decompress_zstd(&buf[offset + 1..], max_decoded_bytes);
                    (dec, res)
                });
                return DecodeStep::Offloaded(handle);
            }
            let dec = decompressor.get_or_insert_with(FrameDecompressor::new);
            DecodeStep::Ready(dec.decompress_zstd(body, max_decoded_bytes))
        }
        other => DecodeStep::Ready(Err(TransportError::Codec(format!(
            "未知传输帧编码标记: 0x{other:02x}"
        )))),
    }
}

#[cfg(test)]
#[path = "codec_tests.rs"]
mod tests;
