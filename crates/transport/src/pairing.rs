//! 一次性 Link 配对码数据结构与编解码（无相机扫码依赖，纯文本粘贴即可配对）。

use std::collections::HashSet;
use std::fmt;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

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
/// 配对码设备名称最大字符数上限（与服务端名称校验保持一致）。
const MAX_PAIRING_NAME_CHARS: usize = 128;

/// 一次性配对码载荷。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

pub const LINK_NAME_MAX_CHARS: usize = 32;

pub fn has_forbidden_name_char(s: &str) -> bool {
    s.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{00AD}'
                    | '\u{061C}'
                    | '\u{115F}'
                    | '\u{1160}'
                    | '\u{17B4}'
                    | '\u{17B5}'
                    | '\u{180E}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{3164}'
                    | '\u{FEFF}'
                    | '\u{FFA0}'
            )
    })
}

fn current_unix_secs() -> Result<i64, PairingError> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| PairingError::InvalidJson("系统时钟早于 Unix 纪元".into()))?
        .as_secs();
    i64::try_from(secs).map_err(|_| PairingError::InvalidJson("系统时间超出表示范围".into()))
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
        let mut payload: Self = serde_json::from_slice(&bytes)
            .map_err(|err| PairingError::InvalidJson(err.to_string()))?;
        if payload.version != 1 {
            return Err(PairingError::UnsupportedVersion(payload.version));
        }
        if !is_valid_relay_id(&payload.node_id) {
            return Err(PairingError::InvalidJson(
                "配对码节点 ID 不能为空且须为合法 ASCII 标识符".into(),
            ));
        }
        if payload.name.chars().count() > MAX_PAIRING_NAME_CHARS
            || has_forbidden_name_char(&payload.name)
        {
            return Err(PairingError::InvalidJson(
                "配对码设备名称须为 1..=128 个可见字符且不得包含控制或不可见字符".into(),
            ));
        }
        let trimmed_name = payload.name.trim();
        if trimmed_name.is_empty() {
            return Err(PairingError::InvalidJson(
                "配对码设备名称须为 1..=128 个可见字符且不得包含控制或不可见字符".into(),
            ));
        }
        payload.name = trimmed_name.to_owned();
        if payload.secret.trim().is_empty() || has_forbidden_name_char(&payload.secret) {
            return Err(PairingError::InvalidJson(
                "配对码密钥不能为空且不得包含控制或不可见字符".into(),
            ));
        }
        if payload.expires_at <= 0 || payload.expires_at <= current_unix_secs()? {
            return Err(PairingError::InvalidJson(
                "配对码已过期或过期时间无效".into(),
            ));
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
        if payload.lan_addrs.is_empty() && payload.relay_url.is_none() {
            return Err(PairingError::InvalidJson(
                "配对码至少需包含一个局域网地址或中继地址".into(),
            ));
        }
        if payload.lan_addrs.len() > MAX_PAIRING_LAN_ADDRS {
            return Err(PairingError::InvalidJson(format!(
                "局域网候选地址过多（上限 {MAX_PAIRING_LAN_ADDRS}）"
            )));
        }
        let mut seen_addrs = HashSet::with_capacity(payload.lan_addrs.len());
        for addr in &payload.lan_addrs {
            let sock: SocketAddr = addr.parse().map_err(|_| {
                PairingError::InvalidJson(format!("配对码包含非法局域网地址: {addr}"))
            })?;
            if !is_allowed_lan_addr(sock) {
                return Err(PairingError::InvalidJson(format!(
                    "配对码局域网地址不在允许范围: {addr}"
                )));
            }
            if !seen_addrs.insert(sock) {
                return Err(PairingError::InvalidJson(format!(
                    "配对码包含重复局域网地址: {addr}"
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

        let mut grouped = code.clone();
        grouped.insert(45, ' ');
        assert_eq!(PairingPayload::decode(&grouped).unwrap(), payload);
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

    #[test]
    fn decode_rejects_dup_addrs_unknown_fields_control_bidi_empty_endpoints_and_expired() {
        let valid = sample_payload();

        // 1. 重复局域网地址（含不同 IPv6 写法归一化到同一 SocketAddr）
        let mut dup = valid.clone();
        dup.lan_addrs = vec!["192.168.1.8:39771".into(), "192.168.1.8:39771".into()];
        assert!(matches!(
            PairingPayload::decode(&dup.encode().expect("encode")),
            Err(PairingError::InvalidJson(_))
        ));

        // 2. 未知 JSON 字段
        let mut unknown = serde_json::to_value(&valid).expect("to value");
        unknown["evil_extra"] = serde_json::json!(true);
        let unknown_code = format!(
            "{PAIRING_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&unknown).expect("json"))
        );
        assert!(matches!(
            PairingPayload::decode(&unknown_code),
            Err(PairingError::InvalidJson(_))
        ));

        // 3. name 空值/超长，以及 name / secret 包含控制、BiDi 或零宽不可见伪造字符
        for bad_name in ["", "   ", &"n".repeat(MAX_PAIRING_NAME_CHARS + 1)] {
            let mut p = valid.clone();
            p.name = bad_name.into();
            assert!(
                PairingPayload::decode(&p.encode().expect("encode")).is_err(),
                "必须拒绝空或超长 name（len={}）",
                bad_name.len()
            );
        }
        let mut exact_max_name = valid.clone();
        exact_max_name.name = "n".repeat(MAX_PAIRING_NAME_CHARS);
        assert!(PairingPayload::decode(&exact_max_name.encode().expect("encode")).is_ok());

        // 带首尾空白的合法名称必须写回 trim 后的规范值，使校验对象与落库值一致。
        let mut padded_name = valid.clone();
        padded_name.name = "  MacBook Pro  ".into();
        let decoded_padded =
            PairingPayload::decode(&padded_name.encode().expect("encode")).expect("decode padded");
        assert_eq!(decoded_padded.name, "MacBook Pro");

        // 原始长度超限（即使 trim 后未超限）也必须拒绝，防止绕过长度校验。
        let mut padded_overlong = valid.clone();
        padded_overlong.name = format!("{}MacBook Pro", " ".repeat(MAX_PAIRING_NAME_CHARS));
        assert!(PairingPayload::decode(&padded_overlong.encode().expect("encode")).is_err());

        for bad_text in [
            "Hub\nFake",
            "Hub\x00",
            "Hub\u{202E}txt",
            "Hub\u{2066}x",
            "Hub\u{200B}x",
            "Hub\u{200C}x",
            "Hub\u{200D}x",
            "Hub\u{2060}x",
            "Hub\u{FEFF}x",
            "Hub\u{2028}x",
            "Hub\u{2029}x",
            "Hub\u{00AD}x",
            "Hub\u{3164}x",
            "Hub\u{115F}x",
            "Hub\u{180E}x",
            "Hub\u{FFA0}x",
        ] {
            let mut bad_name = valid.clone();
            bad_name.name = bad_text.into();
            assert!(
                PairingPayload::decode(&bad_name.encode().expect("encode")).is_err(),
                "必须拒绝非法 name: {bad_text:?}"
            );
            let mut bad_secret = valid.clone();
            bad_secret.secret = bad_text.into();
            assert!(
                PairingPayload::decode(&bad_secret.encode().expect("encode")).is_err(),
                "必须拒绝非法 secret: {bad_text:?}"
            );
        }

        // 4. 空端点（既无 lan_addrs 又无 relay_url）
        let mut empty_ep = valid.clone();
        empty_ep.lan_addrs.clear();
        empty_ep.relay_url = None;
        assert!(matches!(
            PairingPayload::decode(&empty_ep.encode().expect("encode")),
            Err(PairingError::InvalidJson(_))
        ));

        // 5. 已过期 expires_at
        for bad_exp in [0, -1, 1_000_000] {
            let mut expired = valid.clone();
            expired.expires_at = bad_exp;
            assert!(
                PairingPayload::decode(&expired.encode().expect("encode")).is_err(),
                "必须拒绝已过期或无效 expires_at: {bad_exp}"
            );
        }
    }
}
