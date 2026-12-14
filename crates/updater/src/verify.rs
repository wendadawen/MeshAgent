//! 更新清单数据结构、minisign 验签与 semver（含预发布版本）比较。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;

/// Android 发布更新清单（由 CI 生成并经 minisign 签名）。
#[derive(Debug, Clone, Deserialize)]
pub struct AndroidManifest {
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub notes: Option<String>,
}

/// 校验 minisign 签名：兼容 Tauri `.sig`（Base64 包装）与原始 minisign 多行文本。
pub fn verify_minisign(
    pubkey_base64: &str,
    payload: &[u8],
    signature_raw: &str,
) -> Result<(), String> {
    let pk_text =
        decode_maybe_base64(pubkey_base64).map_err(|err| format!("更新公钥格式无效: {err}"))?;
    let pk = PublicKey::decode(&pk_text).map_err(|err| format!("解析更新公钥失败: {err}"))?;
    let sig_text =
        decode_maybe_base64(signature_raw).map_err(|err| format!("更新签名格式无效: {err}"))?;
    let sig = Signature::decode(&sig_text).map_err(|err| format!("解析更新签名失败: {err}"))?;
    // Tauri signer 与现代 minisign 默认输出预哈希（ED / BLAKE2b-512）签名，禁用旧式纯 Ed（Ed）降级。
    pk.verify(payload, &sig, false)
        .map_err(|err| format!("更新清单签名校验失败: {err}"))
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

/// 解析版本号（自动剥离可选前缀 `v` / `V`），严格按 semver 规则比较（正确处理 `-beta.1 < 正式版`）。
pub fn parse_semver(raw: &str) -> Result<Version, String> {
    let clean = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or_else(|| raw.trim());
    Version::parse(clean).map_err(|err| format!("无效版本号 `{raw}`: {err}"))
}

/// 判断远端版本是否严格高于当前版本。
pub fn is_newer_version(current: &str, remote: &str) -> Result<bool, String> {
    let cur = parse_semver(current)?;
    let rem = parse_semver(remote)?;
    Ok(rem.cmp_precedence(&cur).is_gt())
}

/// 校验 64 位十六进制 SHA-256 摘要格式。
pub fn is_valid_sha256_hex(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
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
    fn semver_handles_prerelease_and_v_prefix() {
        assert!(is_newer_version("0.3.14-beta.1", "0.3.14").unwrap());
        assert!(!is_newer_version("0.3.14", "0.3.14-rc.1").unwrap());
        assert!(is_newer_version("v0.3.13", "v0.3.14").unwrap());
        assert!(!is_newer_version("0.3.14", "0.3.14").unwrap());
    }

    #[test]
    fn build_metadata_does_not_change_version_precedence() {
        assert!(!is_newer_version("1.2.3", "1.2.3+build.2").unwrap());
        assert!(!is_newer_version("1.2.3+build.1", "1.2.3+build.2").unwrap());
        assert!(!is_newer_version("1.2.3-rc.1+abc", "1.2.3-rc.1+def").unwrap());
        assert!(is_newer_version("1.2.3-rc.1+build.9", "1.2.3+build.1").unwrap());
    }

    #[test]
    fn validates_sha256_hex() {
        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(!is_valid_sha256_hex(&"z".repeat(64)));
        assert!(!is_valid_sha256_hex("abcd"));
    }
}
