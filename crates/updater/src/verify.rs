//! 更新清单数据结构、minisign 验签、发布包元数据校验与 SHA-256 文件核验。

#[cfg(all(test, feature = "android"))]
use std::path::Path;

#[cfg(feature = "android")]
use crate::android::VerifiedAndroidRelease;
#[cfg(feature = "android")]
use crate::mirror::{has_unsafe_path_str, is_allowed_release_asset};
#[cfg(all(test, feature = "android"))]
use crate::util::open_regular_single_link;
#[cfg(feature = "android")]
use crate::util::{is_newer_version, strip_v_prefix};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use minisign_verify::{PublicKey, Signature};
#[cfg(feature = "android")]
use serde::Deserialize;
#[cfg(feature = "android")]
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
#[cfg(feature = "android")]
use url::Url;

/// Android 发布更新清单（由 CI 生成并经 minisign 签名）。
#[cfg(feature = "android")]
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AndroidManifest {
    pub(crate) version: String,
    pub(crate) url: String,
    pub(crate) sha256: String,
    #[serde(default)]
    pub(crate) size: u64,
    #[serde(default)]
    pub(crate) notes: Option<String>,
}

/// 解析 minisign 公钥与签名对象（兼容 Base64 包装与原始多行文本），供流式与整块验签共用。
pub(crate) fn decode_minisign_pair(
    pubkey_base64: &str,
    signature_raw: &str,
) -> Result<(PublicKey, Signature), String> {
    let pk_text =
        decode_maybe_base64(pubkey_base64).map_err(|err| format!("更新公钥格式无效: {err}"))?;
    let pk = PublicKey::decode(&pk_text).map_err(|err| format!("解析更新公钥失败: {err}"))?;
    let sig_text =
        decode_maybe_base64(signature_raw).map_err(|err| format!("更新签名格式无效: {err}"))?;
    let sig = Signature::decode(&sig_text).map_err(|err| format!("解析更新签名失败: {err}"))?;
    Ok((pk, sig))
}

/// 校验 minisign 签名：兼容 Tauri `.sig`（Base64 包装）与原始 minisign 多行文本。
#[cfg(any(feature = "android", test))]
pub(crate) fn verify_minisign(
    pubkey_base64: &str,
    payload: &[u8],
    signature_raw: &str,
) -> Result<(), String> {
    let (pk, sig) = decode_minisign_pair(pubkey_base64, signature_raw)?;
    // Tauri signer 与现代 minisign 默认输出预哈希（ED / BLAKE2b-512）签名，禁用旧式纯 Ed（Ed）降级。
    pk.verify(payload, &sig, false)
        .map_err(|err| format!("更新清单签名校验失败: {err}"))
}

/// 对已打开的常规文件执行流式 minisign 预哈希验签（避免 200MiB 更新包整包入堆内存）。
#[cfg(feature = "desktop")]
pub(crate) async fn verify_file_minisign(
    file: &mut tokio::fs::File,
    pubkey_base64: &str,
    signature_raw: &str,
) -> Result<(), String> {
    let (pk, sig) = decode_minisign_pair(pubkey_base64, signature_raw)?;
    let mut verifier = pk
        .verify_stream(&sig)
        .map_err(|err| format!("初始化流式签名校验失败: {err}"))?;
    let mut total_bytes: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| format!("读取更新包校验签名失败: {err}"))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        verifier.update(&buf[..n]);
    }
    if total_bytes == 0 {
        return Err("更新包为空".into());
    }
    verifier
        .finalize()
        .map_err(|err| format!("更新包签名校验失败: {err}"))
}

fn decode_maybe_base64(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("untrusted comment:") {
        return Ok(trimmed.to_owned());
    }
    let decoded = STANDARD
        .decode(trimmed)
        .map_err(|err| format!("Base64 解码失败: {err}"))?;
    String::from_utf8(decoded).map_err(|err| format!("UTF-8 解码失败: {err}"))
}

/// 校验 64 位十六进制 SHA-256 摘要格式。
#[cfg(any(feature = "android", test))]
pub(crate) fn is_valid_sha256_hex(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 对已拉取的 Android 更新清单与签名执行完整验签、仓库路径白名单、SHA-256 格式与版本号比较。
#[cfg(feature = "android")]
pub(crate) fn verify_android_manifest(
    repo: &str,
    pubkey_base64: &str,
    current_version: &str,
    manifest_bytes: &[u8],
    sig_bytes: Vec<u8>,
    prefix: Option<&str>,
) -> Result<Option<VerifiedAndroidRelease>, String> {
    let sig_text =
        String::from_utf8(sig_bytes).map_err(|_| "更新签名文件不是有效 UTF-8 文本".to_owned())?;
    if let Err(err) = verify_minisign(pubkey_base64, manifest_bytes, &sig_text) {
        tracing::warn!(prefix = ?prefix, error = %err, "更新源签名校验失败，拒绝该源并切换下一个");
        return Err(err);
    }
    let manifest: AndroidManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|err| format!("解析更新清单 JSON 失败: {err}"))?;
    let raw_asset_url = manifest.url.trim();
    if has_unsafe_path_str(raw_asset_url) {
        return Err("更新清单中的安装包地址包含非法路径转义".into());
    }
    let asset_url = Url::parse(raw_asset_url).map_err(|err| format!("安装包地址无效: {err}"))?;
    if !is_allowed_release_asset(repo, &asset_url) {
        return Err("更新清单中的安装包地址不属于官方发布仓库".into());
    }
    if !is_valid_sha256_hex(&manifest.sha256) {
        return Err("更新清单缺少有效的 SHA-256 校验值".into());
    }
    if !is_newer_version(current_version, &manifest.version)? {
        return Ok(None);
    }
    let notes = manifest
        .notes
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty());
    Ok(Some(VerifiedAndroidRelease {
        version: strip_v_prefix(&manifest.version).to_owned(),
        url: asset_url,
        sha256: manifest.sha256.trim().to_ascii_lowercase(),
        size: manifest.size,
        notes,
        winning_prefix: prefix.map(str::to_owned),
    }))
}

/// 流式校验本地已落盘非空常规单链接文件的 SHA-256（供单测验证软链/硬链/空文件拒绝）。
#[cfg(all(test, feature = "android"))]
pub(crate) async fn verify_existing_file_sha256(path: &Path, expected_hex: &str) -> bool {
    let normalized_expected = expected_hex.trim();
    if !is_valid_sha256_hex(normalized_expected) {
        return false;
    }
    let Ok((mut file, _)) = open_regular_single_link(path).await else {
        return false;
    };
    verify_file_sha256(&mut file, normalized_expected).await
}

/// 对已通过常规单链接检查打开的文件句柄执行流式 SHA-256 核验。
#[cfg(feature = "android")]
pub(crate) async fn verify_file_sha256(file: &mut tokio::fs::File, expected_hex: &str) -> bool {
    let normalized_expected = expected_hex.trim();
    if !is_valid_sha256_hex(normalized_expected) {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                total_bytes = total_bytes.saturating_add(n as u64);
                hasher.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    total_bytes > 0 && hex::encode(hasher.finalize()).eq_ignore_ascii_case(normalized_expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EMBEDDED_PUBKEY;

    #[test]
    fn embedded_pubkey_decodes_cleanly_and_rejects_bad_signature() {
        let err = verify_minisign(EMBEDDED_PUBKEY, b"{\"version\":\"0.3.14\"}", "not-a-sig");
        assert!(err.is_err());
        let pk_text = decode_maybe_base64(EMBEDDED_PUBKEY).unwrap();
        assert!(PublicKey::decode(&pk_text).is_ok());
    }

    #[test]
    fn verifies_prehashed_minisign_vector_with_legacy_disabled() {
        // 来自 minisign-verify 公开测试向量（算法标识 ED，预哈希模式）。
        let pubkey = "untrusted comment: minisign public key E7620F1842B4E81F\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let sig = "untrusted comment: signature from minisign secret key\nRUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\ntrusted comment: timestamp:1633700835\tfile:test\tprehashed\nwLMDjy9FLAuxZ3q4NlEvkgtyhrr0gtTu6KC4KBJdITbbOeAi1zBIYo0v4iTgt8jJpIidRJnp94ABQkJAgAooBQ==";
        assert!(verify_minisign(pubkey, b"test", sig).is_ok());
        assert!(verify_minisign(pubkey, b"tampered", sig).is_err());
    }

    #[test]
    fn validates_sha256_hex() {
        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(!is_valid_sha256_hex(&"z".repeat(64)));
        assert!(!is_valid_sha256_hex("abcd"));
    }
}
