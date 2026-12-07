//! 一次性 Link 配对码数据结构与编解码（无相机扫码依赖，纯文本粘贴即可配对）。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;

/// MeshAgent 配对码统一前缀。
pub const PAIRING_PREFIX: &str = "ma1-";

/// 一次性配对码载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PairingPayload {
    pub version: u8,
    pub node_id: String,
    pub name: String,
    /// 同 Wi-Fi 优先尝试的局域网地址列表（如 `192.168.1.10:39771`）。
    pub lan_addrs: Vec<String>,
    /// 出门走加密中继时的服务地址（第 2 阶段启用）。
    pub relay_url: Option<String>,
    /// Hub 的 Noise 静态公钥（Base64 编码的 32 字节 Curve25519 公钥），用于端到端防中间人校验。
    #[serde(default)]
    pub hub_pub_key: String,
    /// 一次性随机配对密钥。
    pub secret: String,
    /// Unix 秒级过期时间。
    #[ts(type = "number")]
    pub expires_at: i64,
}

/// 配对码解码错误。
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
}

impl PairingPayload {
    /// 编码为便于复制粘贴的 `ma1-...` 配对码字符串。
    pub fn encode(&self) -> Result<String, PairingError> {
        let json =
            serde_json::to_vec(self).map_err(|err| PairingError::InvalidJson(err.to_string()))?;
        Ok(format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    /// 解析配对码字符串（自动忽略空白与换行），并强制校验版本号与 Hub 公钥指纹非空。
    pub fn decode(raw: &str) -> Result<Self, PairingError> {
        let cleaned: String = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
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
        if payload.hub_pub_key.trim().is_empty() {
            return Err(PairingError::MissingHubPubKey);
        }
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_payload_roundtrip() {
        let payload = PairingPayload {
            version: 1,
            node_id: "node-mac-01".into(),
            name: "MacBook Pro".into(),
            lan_addrs: vec!["192.168.1.8:39771".into()],
            relay_url: Some("wss://relay.example.com".into()),
            hub_pub_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            secret: "secret-once".into(),
            expires_at: 1_900_000_000,
        };
        let encoded = payload.encode().ok();
        assert!(encoded.is_some());
        if let Some(code) = encoded {
            let decoded = PairingPayload::decode(&format!("  {code}\n")).ok();
            assert_eq!(decoded, Some(payload));
        }
    }
}
