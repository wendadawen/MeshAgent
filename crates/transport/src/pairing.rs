//! 一次性 Link 配对码数据结构与编解码（无相机扫码依赖，纯文本粘贴即可配对）。

use std::fmt;
use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::crypto::decode_public_key;
use crate::lan::is_allowed_lan_addr;
use crate::shared::is_valid_relay_id;
use crate::wss::{redact_relay_url_for_debug, validate_relay_url};

/// MeshAgent 配对码统一前缀。
pub const PAIRING_PREFIX: &str = "ma1-";

/// 单个配对码允许携带的局域网候选地址上限（防止多网卡自毁或恶意配对码触发并发拨号风暴）。
pub(crate) const MAX_PAIRING_LAN_ADDRS: usize = 16;
/// 配对码原始文本与清洗后最大长度上限（防止超大 Base64 载荷耗尽内存）。
const MAX_PAIRING_RAW_BYTES: usize = 16 * 1024;
const MAX_PAIRING_CLEAN_BYTES: usize = 8 * 1024;

/// 一次性配对码载荷。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPayload {
    pub version: u8,
    pub node_id: String,
    pub name: String,
    /// 同 Wi-Fi 优先尝试的局域网地址列表（如 `192.168.1.10:39771`）。
    pub lan_addrs: Vec<String>,
    /// 出门走加密中继时的服务地址。
    pub relay_url: Option<String>,
    /// Hub 的 Noise 静态公钥（Base64 编码的 32 字节 Curve25519 公钥），用于端到端防中间人校验。
    pub hub_pub_key: String,
    /// 一次性随机配对密钥。
    pub secret: String,
    /// Unix 秒级过期时间。
    pub expires_at: i64,
}

impl fmt::Debug for PairingPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let relay_url = self.relay_url.as_deref().map(redact_relay_url_for_debug);
        f.debug_struct("PairingPayload")
            .field("version", &self.version)
            .field("node_id", &self.node_id)
            .field("name", &self.name)
            .field("lan_addrs", &self.lan_addrs)
            .field("relay_url", &relay_url)
            .field("hub_pub_key", &self.hub_pub_key)
            .field("secret", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// 配对码编解码错误。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("配对码前缀无效，应以 {PAIRING_PREFIX} 开头")]
    InvalidPrefix,
    #[error("配对码 Base64 解码失败: {0}")]
    InvalidBase64(String),
    #[error("配对码内容格式损坏: {0}")]
    InvalidJson(String),
    #[error("不支持的配对码版本: {0}")]
    UnsupportedVersion(u8),
    #[error("配对码缺少 Hub 公钥指纹，请重新生成配对码")]
    MissingHubPubKey,
    #[error("配对码 Hub 公钥指纹无效: {0}")]
    InvalidHubPubKey(String),
}

impl PairingPayload {
    /// 编码为便于复制粘贴的 `ma1-...` 配对码字符串，并校验候选地址数量与总长度上限。
    pub fn encode(&self) -> Result<String, PairingError> {
        if self.lan_addrs.len() > MAX_PAIRING_LAN_ADDRS {
            return Err(PairingError::InvalidJson(format!(
                "局域网候选地址过多（上限 {MAX_PAIRING_LAN_ADDRS}）"
            )));
        }
        let json =
            serde_json::to_vec(self).map_err(|err| PairingError::InvalidJson(err.to_string()))?;
        let encoded = format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
        if encoded.len() > MAX_PAIRING_CLEAN_BYTES {
            return Err(PairingError::InvalidJson("配对码长度超出安全上限".into()));
        }
        Ok(encoded)
    }

    /// 解析配对码字符串（自动忽略空白与换行），并强制校验版本号、Hub 公钥合法性与局域网地址范围。
    pub fn decode(raw: &str) -> Result<Self, PairingError> {
        if raw.len() > MAX_PAIRING_RAW_BYTES {
            return Err(PairingError::InvalidJson("配对码长度超出安全上限".into()));
        }
        let cleaned: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
        if cleaned.len() > MAX_PAIRING_CLEAN_BYTES {
            return Err(PairingError::InvalidJson("配对码长度超出安全上限".into()));
        }
        let Some(body) = cleaned.strip_prefix(PAIRING_PREFIX) else {
            return Err(PairingError::InvalidPrefix);
        };
        let bytes = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|err| PairingError::InvalidBase64(err.to_string()))?;
        let payload: Self = serde_json::from_slice(&bytes)
            .map_err(|err| PairingError::InvalidJson(err.to_string()))?;
        if payload.version != 1 {
            return Err(PairingError::UnsupportedVersion(payload.version));
        }
        if !is_valid_relay_id(&payload.node_id) {
            return Err(PairingError::InvalidJson(
                "配对码节点 ID 不能为空且须为合法 ASCII 标识符".into(),
            ));
        }
        if payload.secret.trim().is_empty() {
            return Err(PairingError::InvalidJson("配对码密钥不能为空".into()));
        }
        if let Some(ref url) = payload.relay_url {
            validate_relay_url(url)
                .map_err(|err| PairingError::InvalidJson(format!("配对码中继地址非法: {err}")))?;
        }
        if payload.hub_pub_key.trim().is_empty() {
            return Err(PairingError::MissingHubPubKey);
        }
        decode_public_key(&payload.hub_pub_key)
            .map_err(|err| PairingError::InvalidHubPubKey(err.to_string()))?;
        if payload.lan_addrs.len() > MAX_PAIRING_LAN_ADDRS {
            return Err(PairingError::InvalidJson(format!(
                "局域网候选地址过多（上限 {MAX_PAIRING_LAN_ADDRS}）"
            )));
        }
        for addr in &payload.lan_addrs {
            let sock: SocketAddr = addr.parse().map_err(|_| {
                PairingError::InvalidJson(format!("配对码包含非法局域网地址: {addr}"))
            })?;
            if !is_allowed_lan_addr(sock) {
                return Err(PairingError::InvalidJson(format!(
                    "配对码局域网地址不在允许范围: {addr}"
                )));
            }
        }
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::NoiseKeypair;

    fn sample_payload() -> PairingPayload {
        let kp = NoiseKeypair::generate().expect("generate keypair");
        PairingPayload {
            version: 1,
            node_id: "node-mac-01".into(),
            name: "MacBook Pro".into(),
            lan_addrs: vec!["192.168.1.8:39771".into()],
            relay_url: Some("wss://relay.example.com".into()),
            hub_pub_key: kp.public_base64(),
            secret: "secret-once".into(),
            expires_at: 1_900_000_000,
        }
    }

    #[test]
    fn pairing_payload_roundtrip_and_invalid_lan_addr_rejection() {
        let payload = sample_payload();
        let code = payload.encode().expect("encode valid payload");
        let decoded = PairingPayload::decode(&format!("  {code}\n")).expect("decode valid payload");
        assert_eq!(decoded, payload);

        let debug_str = format!("{payload:?}");
        assert!(!debug_str.contains("secret-once"));
        assert!(debug_str.contains("[REDACTED]"));

        for bad_addr in [
            "169.254.169.254:80",
            "127.0.0.1:8080/internal?x=1",
            "user:pass@127.0.0.1:8080",
            "8.8.8.8:80",
            "0.0.0.0:39771",
            "127.0.0.1:0",
            "[::]:39771",
            "[fd00::1%3]:39771",
            "[::1]:0",
        ] {
            let mut bad = payload.clone();
            bad.lan_addrs = vec![bad_addr.into()];
            let code = bad.encode().expect("encode bad addr");
            assert!(
                PairingPayload::decode(&code).is_err(),
                "必须拒绝非法局域网地址 {bad_addr}"
            );
        }
    }

    #[test]
    fn encode_rejects_excess_lan_addrs_and_oversized_payload() {
        let mut too_many = sample_payload();
        too_many.lan_addrs = (1..=MAX_PAIRING_LAN_ADDRS + 1)
            .map(|i| format!("192.168.1.{i}:39771"))
            .collect();
        let err = too_many
            .encode()
            .expect_err("超过上限的候选地址必须拒绝编码");
        assert!(err.to_string().contains("候选地址过多"));

        let mut oversized = sample_payload();
        oversized.name = "x".repeat(MAX_PAIRING_CLEAN_BYTES);
        let size_err = oversized.encode().expect_err("超长配对码必须拒绝编码");
        assert!(size_err.to_string().contains("超出安全上限"));
    }

    #[test]
    fn decode_requires_valid_hub_pub_key_without_default_fallback() {
        // 缺少 hub_pub_key 字段的旧版 JSON 不再被 serde(default) 静默接受
        let legacy_json = br#"{"version":1,"node_id":"n1","name":"Hub","lan_addrs":["127.0.0.1:39771"],"relay_url":null,"secret":"s","expires_at":1900000000}"#;
        let legacy_code = format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(legacy_json));
        assert!(matches!(
            PairingPayload::decode(&legacy_code),
            Err(PairingError::InvalidJson(_))
        ));

        // 空公钥拒绝
        let mut empty_key = sample_payload();
        empty_key.hub_pub_key = "   ".into();
        let empty_code = empty_key.encode().expect("encode empty key");
        assert_eq!(
            PairingPayload::decode(&empty_code),
            Err(PairingError::MissingHubPubKey)
        );

        // Curve25519 全零低阶弱公钥与损坏公钥必须被 decode_public_key 拦截
        for bad_key in [
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "not-valid-base64!!!",
            "AAAA",
        ] {
            let mut bad = sample_payload();
            bad.hub_pub_key = bad_key.into();
            let bad_code = bad.encode().expect("encode bad key");
            assert!(
                matches!(
                    PairingPayload::decode(&bad_code),
                    Err(PairingError::InvalidHubPubKey(_))
                ),
                "必须拒绝无效或低阶 Hub 公钥 {bad_key}"
            );
        }
    }

    #[test]
    fn decode_rejects_empty_node_id_secret_and_invalid_relay_url() {
        let valid = sample_payload();
        for bad_node in ["", "   ", "bad node"] {
            let mut p = valid.clone();
            p.node_id = bad_node.into();
            let code = p.encode().expect("encode");
            assert!(
                matches!(
                    PairingPayload::decode(&code),
                    Err(PairingError::InvalidJson(_))
                ),
                "必须拒绝非法 node_id: {bad_node:?}"
            );
        }
        for bad_secret in ["", "   "] {
            let mut p = valid.clone();
            p.secret = bad_secret.into();
            let code = p.encode().expect("encode");
            assert!(
                matches!(
                    PairingPayload::decode(&code),
                    Err(PairingError::InvalidJson(_))
                ),
                "必须拒绝空 secret"
            );
        }
        for bad_relay in [
            "",
            "https://relay.example.com",
            "ws://relay.example.com",
            "wss://user:pass@relay.example.com",
            "wss://relay.example.com#frag",
        ] {
            let mut p = valid.clone();
            p.relay_url = Some(bad_relay.into());
            let code = p.encode().expect("encode");
            assert!(
                matches!(
                    PairingPayload::decode(&code),
                    Err(PairingError::InvalidJson(_))
                ),
                "必须拒绝非法 relay_url: {bad_relay}"
            );
        }
    }

    #[test]
    fn debug_redacts_relay_url_credentials_and_query() {
        let mut p = sample_payload();
        p.relay_url = Some("wss://alice:s3cr3t@relay.example.com/?token=topsecret#frag".into());
        let dbg = format!("{p:?}");
        assert!(!dbg.contains("alice"));
        assert!(!dbg.contains("s3cr3t"));
        assert!(!dbg.contains("topsecret"));
        assert!(!dbg.contains("secret-once"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
