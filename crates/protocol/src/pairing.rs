//! 一次性 Link 配对码数据结构与编解码（无相机扫码依赖，纯文本粘贴即可配对）。

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;

/// MeshAgent 配对码统一前缀。
pub const PAIRING_PREFIX: &str = "ma1-";

/// 一次性配对码载荷。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PairingPayload {
    pub version: u8,
    pub node_id: String,
    pub name: String,
    /// 同 Wi-Fi 优先尝试的局域网地址列表（如 `192.168.1.10:39771`）。
    pub lan_addrs: Vec<String>,
    /// 出门走加密中继时的服务地址。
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

impl fmt::Debug for PairingPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingPayload")
            .field("version", &self.version)
            .field("node_id", &self.node_id)
            .field("name", &self.name)
            .field("lan_addrs", &self.lan_addrs)
            .field("relay_url", &self.relay_url)
            .field("hub_pub_key", &self.hub_pub_key)
            .field("secret", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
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

/// 单个配对码允许携带的局域网候选地址上限（防止恶意配对码触发并发拨号风暴）。
const MAX_PAIRING_LAN_ADDRS: usize = 16;
/// 配对码原始文本与清洗后最大长度上限（防止超大 Base64 载荷耗尽内存）。
const MAX_PAIRING_RAW_BYTES: usize = 16 * 1024;
const MAX_PAIRING_CLEAN_BYTES: usize = 8 * 1024;

/// 判断 IP 是否属于合法局域网/回环/私网地址（拦截公网、未指定地址、组播与 `169.254.0.0/16` 云元数据段）。
fn is_allowed_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local() {
                return false;
            }
            let [a, b, _, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

impl PairingPayload {
    /// 编码为便于复制粘贴的 `ma1-...` 配对码字符串。
    pub fn encode(&self) -> Result<String, PairingError> {
        let json =
            serde_json::to_vec(self).map_err(|err| PairingError::InvalidJson(err.to_string()))?;
        Ok(format!("{PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    /// 解析配对码字符串（自动忽略空白与换行），并强制校验版本号、Hub 公钥指纹与合法局域网地址。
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
        if payload.hub_pub_key.trim().is_empty() {
            return Err(PairingError::MissingHubPubKey);
        }
        if payload.lan_addrs.len() > MAX_PAIRING_LAN_ADDRS {
            return Err(PairingError::InvalidJson(format!(
                "局域网候选地址过多（上限 {MAX_PAIRING_LAN_ADDRS}）"
            )));
        }
        for addr in &payload.lan_addrs {
            let sock: SocketAddr = addr.parse().map_err(|_| {
                PairingError::InvalidJson(format!("配对码包含非法局域网地址: {addr}"))
            })?;
            if sock.port() == 0
                || matches!(sock, SocketAddr::V6(v6) if v6.scope_id() != 0)
                || !is_allowed_lan_ip(sock.ip())
            {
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
            assert_eq!(decoded, Some(payload.clone()));
        }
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
        ] {
            let mut bad = payload.clone();
            bad.lan_addrs = vec![bad_addr.into()];
            if let Ok(code) = bad.encode() {
                assert!(
                    PairingPayload::decode(&code).is_err(),
                    "必须拒绝非法局域网地址 {bad_addr}"
                );
            }
        }
    }
}
