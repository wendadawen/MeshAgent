//! 按 Hub 与 Agent 隔离的模型偏好配置（仅含用户显式确认的模型参数）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(test)]
use ts_rs::TS;

use crate::ProviderKind;

fn default_true() -> bool {
    true
}

fn default_claude_main_ttl() -> ClaudeCacheTtl {
    ClaudeCacheTtl::OneHour
}

fn default_claude_subagent_ttl() -> ClaudeCacheTtl {
    ClaudeCacheTtl::FiveMin
}

/// Claude Code Prompt Cache TTL 档位（仅进程级注入，不改写全局 `~/.claude/settings.json`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
#[serde(rename_all = "snake_case")]
pub enum ClaudeCacheTtl {
    /// 遵循 Claude CLI / 本机默认配置（不额外覆盖）。
    #[default]
    Auto,
    /// 5 分钟短缓存（`5m`）。
    #[serde(rename = "5m")]
    FiveMin,
    /// 1 小时扩展缓存（`1h`）。
    #[serde(rename = "1h")]
    OneHour,
}

impl ClaudeCacheTtl {
    /// 转为 Claude Code CLI 环境变量与 `--settings` 认可的原生字符串；`Auto` 返回 `None`。
    pub const fn as_cli_str(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::FiveMin => Some("5m"),
            Self::OneHour => Some("1h"),
        }
    }
}

/// Claude Code 主会话与子代理 Prompt Cache TTL 配置（默认主会话 `1h`、子代理 `5m`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ClaudeCacheTtlConfig {
    /// 主会话 Prompt Cache TTL（默认 `1h`）。
    #[serde(default = "default_claude_main_ttl")]
    pub main: ClaudeCacheTtl,
    /// 子代理（含 MeshAgent 协作子会话与 Claude 内置子代理）Prompt Cache TTL（默认 `5m`）。
    #[serde(default = "default_claude_subagent_ttl")]
    pub subagent: ClaudeCacheTtl,
}

impl Default for ClaudeCacheTtlConfig {
    fn default() -> Self {
        Self {
            main: ClaudeCacheTtl::OneHour,
            subagent: ClaudeCacheTtl::FiveMin,
        }
    }
}

/// Hub 可调设置。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct HubSettings {
    /// Hub 显示名称（侧栏、配对码与 Link 列表均使用）。
    pub name: String,
    /// 会话无活动多少分钟后释放常驻 CLI 进程；0 表示不休眠。
    pub idle_minutes: u32,
    /// 全局允许主 Agent 调度的模型清单（默认空表示全部拒绝）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub delegated_models: BTreeMap<ProviderKind, Vec<String>>,
    /// 单会话同时运行（含等待审批）的子代理上限（默认 32，范围 1..=256）。
    #[serde(
        default = "crate::serde_util::default_max_running_children",
        deserialize_with = "crate::serde_util::null_as_default_max_running_children"
    )]
    pub max_running_children: u32,
    /// 远程 WSS 中继服务地址（未填表示仅局域网直连）。
    #[serde(default)]
    pub relay_url: Option<String>,
    /// 各厂商自定义自动压缩策略（未包含或空串表示走 CLI 默认；支持 `"off"` / `"85%"` / `"900K"` / 精确 token 数，按厂商能力校验）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub auto_compact: BTreeMap<ProviderKind, String>,
    /// Claude Code 主会话与子代理的 Prompt Cache TTL 策略（默认主会话 `1h`、子代理 `5m`）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    #[cfg_attr(test, ts(as = "Option<ClaudeCacheTtlConfig>", optional))]
    pub claude_cache_ttl: ClaudeCacheTtlConfig,
    /// 是否默认向会话挂载内置隔离浏览器 MCP（按根会话隔离标签页，默认开启）。
    #[serde(
        default = "default_true",
        deserialize_with = "crate::serde_util::null_as_true"
    )]
    pub browser_mcp_enabled: bool,
    /// 按 Agent 记住的用户最近显式提交模型偏好（跨端同步，不含权限、目录、密钥或草稿）。
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub model_prefs: ModelPrefs,
}

/// 创建会话或切换 Agent 时的模型参数选择（`model` 为空表示采用厂商默认模型）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS))]
pub struct ModelSelection {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub fast: bool,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub thinking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub fast: bool,
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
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
    #[serde(default, deserialize_with = "crate::serde_util::null_as_default")]
    pub by_provider: BTreeMap<ProviderKind, ModelPref>,
    /// 各 Agent 被用户显式隐藏的模型 ID 黑名单（厂商新发模型默认可见）。
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<BTreeMap<ProviderKind, Vec<String>>>", optional))]
    pub hidden_models: BTreeMap<ProviderKind, Vec<String>>,
    /// 各 Agent 被用户置顶的常用模型 ID 列表（按置顶顺序排在最前）。
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::serde_util::null_as_default"
    )]
    #[cfg_attr(test, ts(as = "Option<BTreeMap<ProviderKind, Vec<String>>>", optional))]
    pub pinned_models: BTreeMap<ProviderKind, Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let default_ttl = ClaudeCacheTtlConfig::default();
        assert_eq!(default_ttl.main, ClaudeCacheTtl::OneHour);
        assert_eq!(default_ttl.subagent, ClaudeCacheTtl::FiveMin);
        assert_eq!(default_ttl.main.as_cli_str(), Some("1h"));
        assert_eq!(default_ttl.subagent.as_cli_str(), Some("5m"));
        assert_eq!(ClaudeCacheTtl::Auto.as_cli_str(), None);
        let encoded_ttl = serde_json::to_string(&default_ttl)?;
        assert_eq!(encoded_ttl, r#"{"main":"1h","subagent":"5m"}"#);
        assert_eq!(
            serde_json::from_str::<ClaudeCacheTtlConfig>("{}")?,
            default_ttl
        );
        Ok(())
    }
}
