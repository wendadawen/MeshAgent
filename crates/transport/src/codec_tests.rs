//! 传输层 Zstd 压缩编解码单元测试：复用上下文、大小帧卸载、炸弹拦截与错误后重置。

use std::io::Write;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::sync::Mutex;

use super::*;

/// 构造 11 字节但声明指定 `windowLog`（10..=41）的 RFC 8878 合法单帧（1 字节原始块 `'A'`）。
fn craft_zstd_frame_with_window_log(window_log: u8) -> Vec<u8> {
    assert!((10..=41).contains(&window_log));
    let exponent = window_log - 10;
    vec![
        CODEC_ZSTD,
        0x28,
        0xB5,
        0x2F,
        0xFD,          // Zstd 帧魔数
        0x00,          // Frame_Header_Descriptor：Single_Segment=0，包含 Window_Descriptor
        exponent << 3, // Window_Descriptor：mantissa=0，windowSize = 2^window_log
        0x09,
        0x00,
        0x00, // Block_Header：Last_Block=1, Raw_Block(0), Block_Size=1
        b'A',
    ]
}

fn wire_bytes(frame: &EncodedFrame) -> Vec<u8> {
    let mut out = Vec::with_capacity(usize::from(frame.tag().is_some()) + frame.body().len());
    if let Some(tag) = frame.tag() {
        out.push(tag);
    }
    out.extend_from_slice(frame.body());
    out
}

fn decode_sync(
    decompressor: &mut FrameDecompressor,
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
        CODEC_ZSTD => decompressor.decompress_zstd(body, max_decoded_bytes),
        other => Err(TransportError::Codec(format!(
            "未知传输帧编码标记: 0x{other:02x}"
        ))),
    }
}

#[test]
fn small_frames_bypass_compression_and_large_json_compresses_strongly() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();

    let small = br#"{"frame":"heartbeat","ts":1700000000}"#;
    let encoded_small = comp
        .encode(small.to_vec(), 1024 * 1024)
        .expect("encode small");
    assert_eq!(encoded_small.tag(), Some(CODEC_RAW));
    assert!(comp.compressor.is_none(), "小帧直通不应分配 ZSTD_CCtx");
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&encoded_small), 1024 * 1024).expect("decode small"),
        small
    );
    assert!(decomp.decoder.is_none(), "原文解码不应分配 ZSTD_DCtx");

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
    let encoded_big = comp
        .encode(big_json.as_bytes().to_vec(), 1024 * 1024)
        .expect("encode big");
    assert_eq!(encoded_big.tag(), Some(CODEC_ZSTD));
    assert!(
        (1 + encoded_big.body().len()) * 5 < big_json.len(),
        "大型 JSON 帧压缩率应优于 5x（实际 {} -> {}）",
        big_json.len(),
        1 + encoded_big.body().len()
    );
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&encoded_big), 1024 * 1024).expect("decode big"),
        big_json.as_bytes()
    );
}

#[test]
fn base64_random_payload_recovers_expansion_and_incompressible_falls_back_to_raw() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();

    // 伪随机不可压缩二进制（模拟 JPEG/WebP 密文）
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut raw_bin = vec![0u8; 48 * 1024];
    for b in &mut raw_bin {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (state >> 56) as u8;
    }
    // 原始随机字节压不动，必须自动回落原文（无负增益）
    let enc_raw = comp
        .encode(raw_bin.clone(), 1024 * 1024)
        .expect("encode raw");
    assert_eq!(enc_raw.tag(), Some(CODEC_RAW));
    assert_eq!(enc_raw.body().len(), raw_bin.len());

    // 不可压缩帧触发 dstSize_tooSmall 后，复用压缩器必须保持完好并正常压缩下一帧 Base64 负载。
    let b64 = STANDARD.encode(&raw_bin);
    let enc_b64 = comp
        .encode(b64.as_bytes().to_vec(), 1024 * 1024)
        .expect("encode b64");
    assert_eq!(enc_b64.tag(), Some(CODEC_ZSTD));
    assert!(
        1 + enc_b64.body().len() < raw_bin.len() + raw_bin.len() / 10,
        "Base64 膨胀应被大幅回收（原始 {} -> b64 {} -> zstd {}）",
        raw_bin.len(),
        b64.len(),
        1 + enc_b64.body().len()
    );
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&enc_b64), 1024 * 1024).expect("decode b64"),
        b64.as_bytes()
    );
}

#[test]
fn decode_blocks_compression_bomb_and_unknown_tags() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();

    // 1. 常规 512 KiB 压缩炸弹在预认证期必须被立即拦截
    let bomb_plain = vec![b'A'; 512 * 1024];
    let bomb_encoded = comp.encode(bomb_plain, 1024 * 1024).expect("encode bomb");
    assert_eq!(bomb_encoded.tag(), Some(CODEC_ZSTD));
    assert!(bomb_encoded.body().len() < 1024);
    assert!(
        decode_sync(
            &mut decomp,
            &wire_bytes(&bomb_encoded),
            PRE_AUTH_DECODE_LIMIT
        )
        .is_err(),
        "高窗口 512 KiB 压缩炸弹必须在预认证期被立即拦截"
    );

    // 2. 攻击者主动压低 windowLog=16 且不声明 frame_content_size，流式解压硬上限仍必须拦截超 64 KiB 膨胀
    let mut small_win_bomb = vec![CODEC_ZSTD];
    {
        let mut enc = zstd::stream::write::Encoder::new(&mut small_win_bomb, ZSTD_LEVEL)
            .expect("init encoder");
        enc.window_log(16).expect("set window_log=16");
        enc.write_all(&vec![b'A'; 128 * 1024]).expect("write bomb");
        enc.finish().expect("finish bomb");
    }
    assert!(small_win_bomb.len() < 1024);
    assert!(
        matches!(
            zstd::zstd_safe::get_frame_content_size(&small_win_bomb[1..]),
            Ok(None)
        ),
        "流式编码炸弹应未声明 content_size"
    );
    let err = decode_sync(&mut decomp, &small_win_bomb, PRE_AUTH_DECODE_LIMIT)
        .expect_err("小窗口未声明大小流式压缩炸弹必须被解压上限拦截");
    assert!(err.to_string().contains("超出大小上限"));

    // 拦截炸弹后，同一复用解压器必须保持洁净，后续正常帧可无损解压
    let healthy = comp
        .encode(vec![b'H'; 4096], PRE_AUTH_DECODE_LIMIT)
        .expect("encode healthy");
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&healthy), PRE_AUTH_DECODE_LIMIT)
            .expect("decode healthy after bomb"),
        vec![b'H'; 4096]
    );

    // 裸 JSON 等未知编码头统一按未知标记拒绝
    let unknown_err = decode_sync(
        &mut decomp,
        br#"{"frame":"hello","protocol_version":4}"#,
        4096,
    )
    .expect_err("未知编码头必须被拒绝");
    assert!(unknown_err.to_string().contains("未知传输帧编码标记: 0x7b"));

    // 空 Zstd 帧必须被拒绝
    let empty_err = decode_sync(&mut decomp, &[CODEC_ZSTD], PRE_AUTH_DECODE_LIMIT)
        .expect_err("空 Zstd 帧必须被拒绝");
    assert!(empty_err.to_string().contains("为空"));
}

#[test]
fn decode_rejects_high_window_log_oom_bomb_without_large_allocation() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();

    assert_eq!(zstd_window_log_max(PRE_AUTH_DECODE_LIMIT), 16);
    assert_eq!(zstd_window_log_max(32 * 1024 * 1024), 22);
    assert_eq!(zstd_window_log_max(usize::MAX), 22);

    // 恰好命中预认证窗口上限（windowLog = 16）的极小合法帧可正常解压
    let at_limit = craft_zstd_frame_with_window_log(16);
    assert_eq!(
        decode_sync(&mut decomp, &at_limit, PRE_AUTH_DECODE_LIMIT).expect("windowLog=16 合法"),
        b"A"
    );

    // 仅超出 1 级（windowLog = 17，128 KiB 窗口）在预认证期即被立即拒绝，在 128 KiB 限额下可过
    let above_pre_auth = craft_zstd_frame_with_window_log(17);
    assert!(decode_sync(&mut decomp, &above_pre_auth, PRE_AUTH_DECODE_LIMIT).is_err());
    assert_eq!(
        decode_sync(&mut decomp, &above_pre_auth, 128 * 1024)
            .expect("128 KiB 限额允许 windowLog=17"),
        b"A"
    );

    // 11 字节帧声明 windowLog = 27（128 MiB 窗口）：预认证与鉴权后均必须立即拒绝
    let oom_bomb = craft_zstd_frame_with_window_log(27);
    assert_eq!(oom_bomb.len(), 11);
    assert!(decode_sync(&mut decomp, &oom_bomb, PRE_AUTH_DECODE_LIMIT).is_err());
    assert!(decode_sync(&mut decomp, &oom_bomb, 32 * 1024 * 1024).is_err());

    // 正常压缩的 64 KiB 预认证临界帧与 5 MiB 大帧在各自窗口上限内均可无损解码
    let pre_auth_full = vec![b'P'; PRE_AUTH_DECODE_LIMIT];
    let enc_pre = comp
        .encode(pre_auth_full.clone(), PRE_AUTH_DECODE_LIMIT)
        .expect("encode 64K");
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&enc_pre), PRE_AUTH_DECODE_LIMIT).expect("decode 64K"),
        pre_auth_full
    );
    let large_post = vec![b'L'; 5 * 1024 * 1024];
    let enc_post = comp
        .encode(large_post.clone(), 32 * 1024 * 1024)
        .expect("encode 5M");
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&enc_post), 32 * 1024 * 1024).expect("decode 5M"),
        large_post
    );
}

#[test]
fn decode_rejects_concatenated_zstd_frames_and_trailing_bytes() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();

    let single = wire_bytes(
        &comp
            .encode(vec![b'X'; 2048], PRE_AUTH_DECODE_LIMIT)
            .expect("encode single"),
    );
    assert_eq!(single[0], CODEC_ZSTD);

    // 1. 拼接两个合法 Zstd 帧必须被单帧与尾字节校验拒绝
    let mut concat = single.clone();
    concat.extend_from_slice(&single[1..]);
    let concat_err =
        decode_sync(&mut decomp, &concat, PRE_AUTH_DECODE_LIMIT).expect_err("多帧拼接必须被拒绝");
    assert!(concat_err.to_string().contains("多余字节"));

    // 2. 合法 Zstd 帧末尾附加任意垃圾尾字节必须被拒绝
    let mut with_junk = single.clone();
    with_junk.extend_from_slice(b"\x00tail");
    let junk_err = decode_sync(&mut decomp, &with_junk, PRE_AUTH_DECODE_LIMIT)
        .expect_err("尾随字节必须被拒绝");
    assert!(junk_err.to_string().contains("多余字节"));

    // 3. 截断/损坏帧报错后，同一复用解压器仍可正常解码后续合法帧
    let truncated = &single[..single.len() - 3];
    assert!(decode_sync(&mut decomp, truncated, PRE_AUTH_DECODE_LIMIT).is_err());
    assert!(decode_sync(&mut decomp, &[CODEC_ZSTD, 0xFF, 0x00, 0x11, 0x22], 4096).is_err());
    assert_eq!(
        decode_sync(&mut decomp, &single, PRE_AUTH_DECODE_LIMIT)
            .expect("损坏帧后复用解压器应保持洁净"),
        vec![b'X'; 2048]
    );
}

async fn decode_via_start(
    decompressor: &mut Option<FrameDecompressor>,
    buf: Vec<u8>,
    offset: usize,
    limit: usize,
) -> Result<Vec<u8>, TransportError> {
    match start_decode_frame(decompressor, buf, offset, limit, false) {
        DecodeStep::Ready(res) => res,
        DecodeStep::ReadyLegacyJson(plain) => Ok(plain),
        DecodeStep::Offloaded(handle) => {
            let (dec, res) = handle.await.expect("join decode");
            *decompressor = Some(dec);
            res
        }
    }
}

#[tokio::test]
async fn async_codec_reuses_contexts_across_mixed_sizes_and_offloads_large_frames() {
    let compressor = Arc::new(Mutex::new(FrameCompressor::new()));
    let mut decompressor = Some(FrameDecompressor::new());
    let limit = 4 * 1024 * 1024;

    // 覆盖空帧、小帧(<512B)、中帧(512B..64KiB)、大可压缩帧(>64KiB)、大不可压缩帧(>64KiB)连续往返
    let mut random_big = vec![0u8; 192 * 1024 + 7];
    let mut rng: u64 = 0x517c_c1b7_2722_0a95;
    for b in &mut random_big {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    let cases = vec![
        Vec::new(),
        b"tiny".to_vec(),
        vec![b'M'; 4096],
        vec![b'B'; 256 * 1024 + 13],
        random_big,
        b"tail-small".to_vec(),
    ];

    for (idx, plain) in cases.into_iter().enumerate() {
        let encoded = encode_frame_async(&compressor, plain.clone(), limit)
            .await
            .expect("async encode");
        if plain.len() < COMPRESS_MIN_BYTES {
            assert_eq!(encoded.tag(), Some(CODEC_RAW), "case {idx}");
        }
        // 模拟 Noise 单分片解密输出（带 1 字节前导分片标记 offset=1）
        let mut framed = Vec::with_capacity(2 + encoded.body().len());
        framed.push(0x01);
        framed.push(encoded.tag().expect("encoded tag"));
        framed.extend_from_slice(encoded.body());
        let decoded = decode_via_start(&mut decompressor, framed, 1, limit)
            .await
            .expect("async decode");
        assert_eq!(decoded, plain, "case {idx} 往返内容不一致");
    }

    // 未声明 content_size 的流式大炸弹在异步卸载路径上同样被严格截断且不污染复用解压器
    let mut streaming_bomb = vec![0x01, CODEC_ZSTD];
    {
        let mut enc = zstd::stream::write::Encoder::new(&mut streaming_bomb, ZSTD_LEVEL)
            .expect("init encoder");
        enc.window_log(16).expect("window_log");
        enc.write_all(&vec![b'Z'; 512 * 1024]).expect("write");
        enc.finish().expect("finish");
    }
    let bomb_err = decode_via_start(&mut decompressor, streaming_bomb, 1, 128 * 1024)
        .await
        .expect_err("异步卸载路径必须拦截未声明大小 Zstd 炸弹");
    assert!(bomb_err.to_string().contains("超出大小上限"));

    // 炸弹之后继续异步解压大帧仍可正常复用
    let after = vec![b'K'; 96 * 1024];
    let enc_after = encode_frame_async(&compressor, after.clone(), limit)
        .await
        .expect("encode after bomb");
    let mut framed_after = Vec::with_capacity(1 + enc_after.body().len());
    framed_after.push(enc_after.tag().expect("after tag"));
    framed_after.extend_from_slice(enc_after.body());
    let dec_after = decode_via_start(&mut decompressor, framed_after, 0, limit)
        .await
        .expect("decode after bomb");
    assert_eq!(dec_after, after);
}

#[test]
fn start_decode_frame_allows_legacy_json_only_when_enabled_and_bounded() {
    let mut decompressor = Some(FrameDecompressor::new());
    let hello = br#"{"frame":"hello","protocol_version":4}"#;
    let mut framed = vec![0x01];
    framed.extend_from_slice(hello);

    match start_decode_frame(
        &mut decompressor,
        framed.clone(),
        1,
        PRE_AUTH_DECODE_LIMIT,
        true,
    ) {
        DecodeStep::ReadyLegacyJson(out) => assert_eq!(out, hello),
        _ => panic!("首帧 0x7b 应按旧版纯 JSON 直通"),
    }

    match start_decode_frame(&mut decompressor, framed, 1, PRE_AUTH_DECODE_LIMIT, false) {
        DecodeStep::Ready(Err(err)) => {
            assert!(err.to_string().contains("未知传输帧编码标记: 0x7b"));
        }
        _ => panic!("非首帧 0x7b 必须被拒绝"),
    }

    let oversized = vec![b'{'; PRE_AUTH_DECODE_LIMIT + 1];
    match start_decode_frame(&mut decompressor, oversized, 0, PRE_AUTH_DECODE_LIMIT, true) {
        DecodeStep::Ready(Err(err)) => assert!(err.to_string().contains("超出大小上限")),
        _ => panic!("超限旧版纯 JSON 必须被拒绝"),
    }
}

#[test]
fn large_already_compressed_magic_and_entropy_payloads_take_raw_fast_path() {
    let mut comp = FrameCompressor::new();
    let mut decomp = FrameDecompressor::new();
    let limit = 4 * 1024 * 1024;

    // 1. 常见已压缩魔数大帧（> 16 KiB）必须零分配直通 Raw，且不触发 ZSTD_CCtx 初始化。
    let magics: &[&[u8]] = &[
        b"\x89PNG\r\n\x1a\nxxxx",
        b"\xFF\xD8\xFF\xE0xxxxxxxx",
        b"RIFF\x00\x00\x00\x00WEBP",
        b"PK\x03\x04xxxxxxxx",
        b"\x1F\x8B\x08\x00xxxxxxxx",
        b"\x28\xB5\x2F\xFDxxxxxxxx",
        b"\x00\x00\x00\x18ftypmp42",
    ];
    for magic in magics {
        let mut buf = vec![0u8; 32 * 1024];
        buf[..magic.len()].copy_from_slice(magic);
        let enc = comp.encode(buf.clone(), limit).expect("encode magic");
        assert_eq!(enc.tag(), Some(CODEC_RAW));
        assert!(comp.compressor.is_none(), "魔数快判不应初始化 ZSTD_CCtx");
        assert_eq!(
            decode_sync(&mut decomp, &wire_bytes(&enc), limit).expect("decode magic"),
            buf
        );
    }

    // 2. 无已知魔数的高熵不可压缩大帧（256 KiB）经 4 KiB 采样探针直接回落 Raw，
    //    随后同压缩器仍能正常压缩 256 KiB 高冗余大帧并无损往返。
    let mut rng: u64 = 0x736f_6d65_7073_6575;
    let mut entropy = vec![0u8; 256 * 1024];
    for b in &mut entropy {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    let enc_ent = comp.encode(entropy.clone(), limit).expect("encode entropy");
    assert_eq!(enc_ent.tag(), Some(CODEC_RAW));
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&enc_ent), limit).expect("decode entropy"),
        entropy
    );

    let compressible =
        b"{\"event\":\"delta\",\"text\":\"mesh-agent-transport-probe\"}\n".repeat(4800);
    let enc_comp = comp
        .encode(compressible.clone(), limit)
        .expect("encode compressible");
    assert_eq!(enc_comp.tag(), Some(CODEC_ZSTD));
    assert!(enc_comp.body().len() * 10 < compressible.len());
    assert_eq!(
        decode_sync(&mut decomp, &wire_bytes(&enc_comp), limit).expect("decode compressible"),
        compressible
    );
}
