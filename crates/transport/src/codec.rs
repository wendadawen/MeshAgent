//! 传输层加密前明文帧压缩编解码（Zstd）。
//!
//! - 位于 Noise XX 端到端加密的明文侧：发送前压缩、解密后解压，密文传输依然保持零可观测明文且享受完整 AEAD 验签。
//! - 单字节编码头：`0x00` 表示未压缩原文，`0x01` 表示 Zstd 压缩帧；小帧或负增益帧自动直通，零 CPU 浪费。
//! - 解压采用流式硬上限（未认证期 64 KiB，鉴权放行后 32 MiB），彻底拦截压缩炸弹 OOM。

use std::io::Read;

use crate::traits::TransportError;

const CODEC_RAW: u8 = 0x00;
const CODEC_ZSTD: u8 = 0x01;
/// 低于该阈值的短帧（如心跳、短指令）直接原文发送，避免压缩头与字典初始化开销。
const COMPRESS_MIN_BYTES: usize = 512;
/// 压缩后净节省不足该字节数时回落原文，避免对已高度熵编码的小块做负增益压缩。
const COMPRESS_MIN_SAVING_BYTES: usize = 32;
/// Zstd 默认压缩级别（兼顾 JSON/代码 4x~8x 压缩率与移动端毫秒级编解码速度）。
const ZSTD_LEVEL: i32 = 3;

/// 未完成 Link 鉴权前的单帧解压明文上限（与底层读限额对齐，杜绝未认证压缩炸弹）。
pub(crate) const PRE_AUTH_DECODE_LIMIT: usize = 64 * 1024;

/// 对待加密明文帧添加单字节编码头并按收益决定是否启用 Zstd 压缩。
pub(crate) fn encode_frame(
    payload: &[u8],
    max_plain_bytes: usize,
) -> Result<Vec<u8>, TransportError> {
    if payload.len() > max_plain_bytes {
        return Err(TransportError::Codec(format!(
            "待加密帧超出大小上限（{} > {max_plain_bytes}）",
            payload.len()
        )));
    }
    if payload.len() >= COMPRESS_MIN_BYTES
        && let Ok(compressed) = zstd::bulk::compress(payload, ZSTD_LEVEL)
        && compressed.len().saturating_add(COMPRESS_MIN_SAVING_BYTES) < payload.len()
    {
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(CODEC_ZSTD);
        out.extend_from_slice(&compressed);
        return Ok(out);
    }
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(CODEC_RAW);
    out.extend_from_slice(payload);
    Ok(out)
}

/// 解码解密后的传输帧，严格校验流式解压上限并拒绝非法/旧版编码头。
pub(crate) fn decode_frame(
    encoded: &[u8],
    max_decoded_bytes: usize,
) -> Result<Vec<u8>, TransportError> {
    let (&tag, body) = encoded
        .split_first()
        .ok_or_else(|| TransportError::Codec("传输帧缺少编码头".into()))?;
    match tag {
        CODEC_RAW => {
            if body.len() > max_decoded_bytes {
                return Err(TransportError::Codec("解码后消息超出大小上限".into()));
            }
            Ok(body.to_vec())
        }
        CODEC_ZSTD => {
            let decoder = zstd::stream::read::Decoder::new(body)
                .map_err(|e| TransportError::Codec(format!("初始化 Zstd 解压器失败: {e}")))?;
            let limit = u64::try_from(max_decoded_bytes)
                .unwrap_or(u64::MAX - 1)
                .saturating_add(1);
            let mut bounded = decoder.take(limit);
            let mut out = Vec::with_capacity(body.len().min(max_decoded_bytes));
            bounded
                .read_to_end(&mut out)
                .map_err(|e| TransportError::Codec(format!("Zstd 解压失败: {e}")))?;
            if out.len() > max_decoded_bytes {
                return Err(TransportError::Codec("解压后消息超出大小上限".into()));
            }
            Ok(out)
        }
        b'{' => Err(TransportError::Codec(
            "传输协议版本不匹配，请将 Hub 与客户端更新至最新版本".into(),
        )),
        other => Err(TransportError::Codec(format!(
            "未知传输帧编码标记: 0x{other:02x}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn small_frames_bypass_compression_and_large_json_compresses_strongly() {
        let small = br#"{"frame":"heartbeat","ts":1700000000}"#;
        let encoded_small = encode_frame(small, 1024 * 1024).expect("encode small");
        assert_eq!(encoded_small[0], CODEC_RAW);
        assert_eq!(
            decode_frame(&encoded_small, 1024 * 1024).expect("decode small"),
            small
        );

        let mut big_json = String::from(r#"{"frame":"response","events":["#);
        for i in 0..200 {
            if i > 0 {
                big_json.push(',');
            }
            big_json.push_str(&format!(
                r#"{{"seq":{i},"ts":1798170000000,"session_id":"sess-001","event":{{"type":"text_delta","text":"fn process_batch(items: &[Item]) -> Result<usize> {{ Ok(items.len()) }}\n"}}}}"#
            ));
        }
        big_json.push_str("]}");
        let encoded_big = encode_frame(big_json.as_bytes(), 1024 * 1024).expect("encode big");
        assert_eq!(encoded_big[0], CODEC_ZSTD);
        assert!(
            encoded_big.len() * 5 < big_json.len(),
            "大型 JSON 帧压缩率应优于 5x（实际 {} -> {}）",
            big_json.len(),
            encoded_big.len()
        );
        assert_eq!(
            decode_frame(&encoded_big, 1024 * 1024).expect("decode big"),
            big_json.as_bytes()
        );
    }

    #[test]
    fn base64_random_payload_recovers_expansion_and_incompressible_falls_back_to_raw() {
        // 伪随机不可压缩二进制（模拟 JPEG/WebP 密文）
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut raw_bin = vec![0u8; 48 * 1024];
        for b in &mut raw_bin {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (state >> 56) as u8;
        }
        // 原始随机字节压不动，必须自动回落原文（无负增益）
        let enc_raw = encode_frame(&raw_bin, 1024 * 1024).expect("encode raw");
        assert_eq!(enc_raw[0], CODEC_RAW);
        assert_eq!(enc_raw.len(), raw_bin.len() + 1);

        // 同样随机图经 Base64 膨胀 +33% 后，Zstd FSE 自动回收约 22%~25% 膨胀回到接近原二进制体量
        let b64 = STANDARD.encode(&raw_bin);
        let enc_b64 = encode_frame(b64.as_bytes(), 1024 * 1024).expect("encode b64");
        assert_eq!(enc_b64[0], CODEC_ZSTD);
        assert!(
            enc_b64.len() < raw_bin.len() + raw_bin.len() / 10,
            "Base64 膨胀应被大幅回收（原始 {} -> b64 {} -> zstd {}）",
            raw_bin.len(),
            b64.len(),
            enc_b64.len()
        );
        assert_eq!(
            decode_frame(&enc_b64, 1024 * 1024).expect("decode b64"),
            b64.as_bytes()
        );
    }

    #[test]
    fn decode_blocks_compression_bomb_and_legacy_json_frames() {
        let bomb_plain = vec![b'A'; 512 * 1024];
        let bomb_encoded = encode_frame(&bomb_plain, 1024 * 1024).expect("encode bomb");
        assert_eq!(bomb_encoded[0], CODEC_ZSTD);
        assert!(bomb_encoded.len() < 1024);

        // 未认证 64 KiB 上限必须立即拦截 512 KiB 压缩炸弹
        let err =
            decode_frame(&bomb_encoded, PRE_AUTH_DECODE_LIMIT).expect_err("压缩炸弹必须被限额拦截");
        assert!(err.to_string().contains("超出大小上限"));

        // 旧版未加编码头的裸 JSON 帧应给出明确升级提示
        let legacy_err = decode_frame(br#"{"frame":"hello","protocol_version":4}"#, 4096)
            .expect_err("旧版裸 JSON 应被拒绝");
        assert!(legacy_err.to_string().contains("版本不匹配"));
    }
}
