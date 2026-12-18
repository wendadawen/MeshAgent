//! 按 Hub 与 Agent 隔离的模型偏好配置（仅含用户显式确认的模型参数）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::ProviderKind;

/// 创建会话或切换 Agent 时的模型参数选择（`model` 为空表示采用厂商默认模型）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ModelSelection {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub context_tier: Option<String>,
}

/// 单个 Agent 最近一次由用户显式确认的模型参数偏好（不含权限、工作目录、密钥或草稿）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ModelPref {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_tier: Option<String>,
}

/// 单个 Hub 内按 Agent 隔离的模型偏好集合（仅记录用户显式确认项）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ModelPrefs {
    /// 最近一次用户显式确认使用的 Agent。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_provider: Option<ProviderKind>,
    /// 各 Agent 最近一次显式确认的模型参数。
    #[serde(default)]
    pub by_provider: BTreeMap<ProviderKind, ModelPref>,
    /// 各 Agent 被用户显式隐藏的模型 ID 黑名单（厂商新发模型默认可见，不会被旧白名单藏死）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(test, ts(as = "Option<BTreeMap<ProviderKind, Vec<String>>>", optional))]
    pub hidden_models: BTreeMap<ProviderKind, Vec<String>>,
    /// 各 Agent 被用户置顶的常用模型 ID 列表（按置顶顺序排在最前）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(test, ts(as = "Option<BTreeMap<ProviderKind, Vec<String>>>", optional))]
    pub pinned_models: BTreeMap<ProviderKind, Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HubSettings;

    #[test]
    fn model_prefs_roundtrip_and_optional_omission() -> Result<(), serde_json::Error> {
        let minimal = ModelPref {
            model: "mock-fast".into(),
            effort: None,
            fast: true,
            thinking: false,
            context_tier: None,
        };
        let encoded = serde_json::to_string(&minimal)?;
        assert!(!encoded.contains("effort"));
        assert!(!encoded.contains("context_tier"));
        assert_eq!(serde_json::from_str::<ModelPref>(&encoded)?, minimal);

        let full = ModelPref {
            model: "mock-pro".into(),
            effort: Some("high".into()),
            fast: false,
            thinking: true,
            context_tier: Some("1m".into()),
        };
        let prefs = ModelPrefs {
            last_provider: Some(ProviderKind::Claude),
            by_provider: BTreeMap::from([
                (ProviderKind::Mock, minimal),
                (ProviderKind::Claude, full),
            ]),
            hidden_models: BTreeMap::from([(ProviderKind::Claude, vec!["haiku".into()])]),
            pinned_models: BTreeMap::from([(ProviderKind::Claude, vec!["sonnet".into()])]),
        };
        let raw = serde_json::to_string(&prefs)?;
        assert_eq!(serde_json::from_str::<ModelPrefs>(&raw)?, prefs);

        let empty = ModelPrefs::default();
        let empty_raw = serde_json::to_string(&empty)?;
        assert!(!empty_raw.contains("last_provider"));
        assert!(!empty_raw.contains("hidden_models"));
        assert!(!empty_raw.contains("pinned_models"));
        assert_eq!(serde_json::from_str::<ModelPrefs>("{}")?, empty);
        Ok(())
    }

    #[test]
    fn legacy_hub_settings_without_model_prefs_defaults_empty() -> Result<(), serde_json::Error> {
        let legacy_json = r#"{
            "name": "MacBook",
            "idle_minutes": 15,
            "enabled_models": {"claude": ["sonnet"]},
            "delegated_models": {},
            "relay_url": null,
            "auto_compact": {}
        }"#;
        let settings: HubSettings = serde_json::from_str(legacy_json)?;
        assert_eq!(settings.model_prefs, ModelPrefs::default());
        assert_eq!(settings.model_prefs.last_provider, None);
        assert!(settings.model_prefs.by_provider.is_empty());

        let legacy_pref: ModelPref = serde_json::from_str(
            r#"{"model":"sonnet","permission":"auto","dir":"/tmp","drafts":"x"}"#,
        )?;
        assert_eq!(
            legacy_pref,
            ModelPref {
                model: "sonnet".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
            }
        );
        let serialized = serde_json::to_string(&legacy_pref)?;
        for forbidden in ["permission", "dir", "drafts"] {
            assert!(!serialized.contains(forbidden));
        }
        Ok(())
    }
}
