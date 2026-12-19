//! Claude Code 动态模型/能力发现、零重启 `apply_flag_settings` 热切与企业 MCP 兼容辅助。

use std::collections::HashMap;
use std::path::Path;

use mesh_protocol::ModelInfo;
use serde_json::{Value, json};

use crate::json_util::str_field;
use crate::traits::ProviderError;

const CONTEXT_WINDOW_1M_THRESHOLD: u64 = 1_000_000;

/// 从 `initialize` 控制回包提取的账号身份摘要（用于缓存隔离与登出检测，不碰钥匙串）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct InitAccount {
    pub email: Option<String>,
    pub workspace_id: Option<String>,
    pub subscription_type: Option<String>,
    pub token_source: Option<String>,
    pub api_key_source: Option<String>,
}

impl InitAccount {
    /// 生成稳定的账号切换比对键；若邮箱与工作区均缺失则返回 `None`。
    pub(super) fn identity_key(&self) -> Option<String> {
        if self.email.is_none() && self.workspace_id.is_none() {
            return None;
        }
        Some(format!(
            "{}|{}",
            self.email.as_deref().unwrap_or(""),
            self.workspace_id.as_deref().unwrap_or("")
        ))
    }
}

/// 解包控制回包的外层 `response` 字段（兼容原始负载与 `control_response.response.response`）。
pub(super) fn unwrap_control_payload(val: &Value) -> &Value {
    let inner = val.get("response").filter(|v| v.is_object()).unwrap_or(val);
    inner
        .get("response")
        .filter(|v| v.is_object())
        .unwrap_or(inner)
}

/// 从 `initialize` 回包提取 CLI 版本号。
pub(super) fn extract_init_version(init: &Value) -> Option<String> {
    let payload = unwrap_control_payload(init);
    payload
        .get("claude_code_version")
        .or_else(|| payload.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 从 `initialize` 回包提取账号元信息（无邮箱/订阅信息则返回 `None`）。
pub(super) fn extract_init_account(init: &Value) -> Option<InitAccount> {
    let payload = unwrap_control_payload(init);
    let obj = payload.get("account")?.as_object()?;
    let pick = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let account = InitAccount {
        email: pick("email"),
        workspace_id: pick("workspaceId").or_else(|| pick("workspace_id")),
        subscription_type: pick("subscriptionType").or_else(|| pick("subscription_type")),
        token_source: pick("tokenSource").or_else(|| pick("token_source")),
        api_key_source: pick("apiKeySource").or_else(|| pick("api_key_source")),
    };
    if account.email.is_none()
        && account.workspace_id.is_none()
        && account.subscription_type.is_none()
        && account.token_source.is_none()
        && account.api_key_source.is_none()
    {
        return None;
    }
    Some(account)
}

fn strip_context_suffix(id: &str) -> (&str, bool) {
    let trimmed = id.trim();
    if let Some((head, tail)) = trimmed.split_once('[') {
        let is_1m = tail.trim_end_matches(']').trim().eq_ignore_ascii_case("1m");
        (head.trim(), is_1m)
    } else {
        (trimmed, false)
    }
}

/// 从 Claude Code `initialize` 控制回包解析真实模型列表与能力（含自定义/内网网关模型）。
/// 跳过 `value == "default"` 指针项；对同基座模型的 `[1m]` 条目合并为上下文窗口档位。
pub(super) fn parse_initialize_models(init: &Value) -> Vec<ModelInfo> {
    let payload = unwrap_control_payload(init);
    let Some(items) = payload.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models: Vec<ModelInfo> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for item in items {
        let raw_value = str_field(item, "value").unwrap_or("").trim();
        if raw_value.is_empty() || raw_value.eq_ignore_ascii_case("default") {
            continue;
        }
        let (base_id, value_is_1m) = strip_context_suffix(raw_value);
        if base_id.is_empty() {
            continue;
        }
        let resolved_is_1m = str_field(item, "resolvedModel")
            .map(|r| strip_context_suffix(r).1)
            .unwrap_or(false);
        let ctx_window = item
            .get("contextWindow")
            .or_else(|| item.get("context_window"))
            .or_else(|| item.get("maxContextTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let has_1m = value_is_1m || resolved_is_1m || ctx_window >= CONTEXT_WINDOW_1M_THRESHOLD;
        let has_200k = !value_is_1m && !resolved_is_1m && ctx_window < CONTEXT_WINDOW_1M_THRESHOLD;

        let reported_efforts: Vec<String> = item
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let supports_effort = item
            .get("supportsEffort")
            .and_then(Value::as_bool)
            .unwrap_or(!reported_efforts.is_empty());
        let efforts = if supports_effort {
            reported_efforts
        } else {
            Vec::new()
        };
        let default_effort = if efforts.iter().any(|e| e == "high") {
            Some("high".to_owned())
        } else {
            efforts.first().cloned()
        };
        let supports_fast = item
            .get("supportsFastMode")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let supports_thinking = item
            .get("supportsThinkingOff")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || item
                .get("supportsAdaptiveThinking")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let label = str_field(item, "displayName")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(base_id)
            .to_owned();

        let key = base_id.to_ascii_lowercase();
        if let Some(&idx) = index_by_id.get(&key) {
            let existing = &mut models[idx];
            if has_1m && !existing.context_tiers.iter().any(|t| t == "1m") {
                if existing.context_tiers.is_empty() {
                    existing.context_tiers.push("200k".into());
                }
                existing.context_tiers.push("1m".into());
                if existing.default_context_tier.is_none() {
                    existing.default_context_tier = Some("200k".into());
                }
            }
            if existing.efforts.is_empty() && !efforts.is_empty() {
                existing.efforts = efforts;
                existing.default_effort = default_effort;
            }
            existing.supports_fast |= supports_fast;
            existing.supports_thinking |= supports_thinking;
            continue;
        }

        let is_haiku = key == "haiku" || key.contains("claude-haiku");
        let (context_tiers, default_context_tier) = if has_1m && has_200k {
            (vec!["200k".into(), "1m".into()], Some("200k".into()))
        } else if has_1m {
            (vec!["200k".into(), "1m".into()], Some("1m".into()))
        } else if ctx_window > 0 && ctx_window < CONTEXT_WINDOW_1M_THRESHOLD {
            (vec!["200k".into()], Some("200k".into()))
        } else if !is_haiku && supports_effort {
            (vec!["200k".into(), "1m".into()], Some("200k".into()))
        } else {
            (Vec::new(), None)
        };

        index_by_id.insert(key, models.len());
        models.push(ModelInfo {
            id: base_id.to_owned(),
            label,
            efforts,
            default_effort,
            supports_fast,
            supports_thinking,
            default_thinking: false,
            supports_image: true,
            context_tiers,
            default_context_tier,
        });
    }
    models
}

/// 判定是否可以通过 `apply_flag_settings` 原地热切而无需重启常驻进程。
/// - 切换 `alwaysThinkingEnabled` 必须重启进程；
/// - 将 `effort` 从显式值清空为 `None`（恢复用户 settings 默认）必须重启进程。
pub(super) fn can_apply_flag_settings_live(
    applied_effort: Option<&str>,
    next_effort: Option<&str>,
    applied_thinking: Option<bool>,
    next_thinking: bool,
) -> bool {
    if let Some(prev_thinking) = applied_thinking
        && prev_thinking != next_thinking
    {
        return false;
    }
    !(next_effort.is_none() && applied_effort.is_some())
}

/// 判定控制通道返回错误是否表示 CLI 不支持 `apply_flag_settings`，以便优雅降级为重启进程。
/// 仅用于 `apply_flag_settings` 自身失败，严禁匹配裸 `"unknown"` 以免误伤其他业务错误。
pub(super) fn is_flag_settings_unsupported(err: &ProviderError) -> bool {
    let ProviderError::Process(detail) = err else {
        return false;
    };
    let lower = detail.to_ascii_lowercase();
    [
        "unknown control subtype",
        "unknown subtype",
        "unsupported control subtype",
        "unsupported subtype",
        "unrecognized subtype",
        "unrecognized control",
        "invalid subtype",
        "not supported",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 构造 `apply_flag_settings` 控制请求体，热更新 `effortLevel` 与 `fastMode`。
pub(super) fn build_flag_settings_request(effort: Option<&str>, fast: bool) -> Value {
    let mut settings = serde_json::Map::new();
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        settings.insert("effortLevel".into(), Value::String(eff.to_owned()));
    }
    settings.insert(
        "fastMode".into(),
        if fast { Value::Bool(true) } else { Value::Null },
    );
    json!({
        "subtype": "apply_flag_settings",
        "settings": settings,
    })
}

/// 构造启动 `--settings` JSON：默认仅关闭沙箱，按需合并 `fastMode` 与 `alwaysThinkingEnabled`。
pub(super) fn build_launch_settings_json(fast: bool, thinking: bool) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("sandbox".into(), json!({ "enabled": false }));
    if fast {
        obj.insert("fastMode".into(), Value::Bool(true));
    }
    if thinking {
        obj.insert("alwaysThinkingEnabled".into(), Value::Bool(true));
    }
    Value::Object(obj).to_string()
}

/// `--resume` 且挂载 MCP 服务时注入 `MCP_CONNECTION_NONBLOCKING=0`，避免恢复会话首轮抢跑漏工具。
pub(super) fn apply_resume_mcp_env(
    env: &mut Vec<(String, String)>,
    has_resume: bool,
    has_mcp: bool,
) {
    if !has_resume || !has_mcp {
        return;
    }
    if !env.iter().any(|(k, _)| k == "MCP_CONNECTION_NONBLOCKING") {
        env.push(("MCP_CONNECTION_NONBLOCKING".into(), "0".into()));
    }
}

/// 返回当前平台的企业受管 `managed-mcp.json` 路径。
pub(super) fn managed_mcp_config_path() -> &'static str {
    if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-mcp.json"
    } else if cfg!(windows) {
        r"C:\Program Files\ClaudeCode\managed-mcp.json"
    } else {
        "/etc/claude-code/managed-mcp.json"
    }
}

pub(super) fn has_managed_mcp_config_at(path: &Path) -> bool {
    path.exists()
}

pub(super) fn has_managed_mcp_config() -> bool {
    has_managed_mcp_config_at(Path::new(managed_mcp_config_path()))
}

/// 存在企业受管 `managed-mcp.json` 时，Claude Code 会拒绝 `--strict-mcp-config` 并在 init 前退出。
pub(super) fn should_use_strict_mcp_config(managed_mcp_exists: bool) -> bool {
    !managed_mcp_exists
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_200k_context_window_is_not_overridden_with_1m_tier() {
        let init = json!({
            "models": [{
                "value": "custom-sonnet",
                "displayName": "Custom 200K",
                "contextWindow": 200_000,
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "high"]
            }]
        });
        let models = parse_initialize_models(&init);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].context_tiers, vec!["200k"]);
        assert_eq!(models[0].default_context_tier.as_deref(), Some("200k"));
    }

    #[test]
    fn flag_settings_unsupported_ignores_generic_errors_mentioning_method_name() {
        assert!(!is_flag_settings_unsupported(&ProviderError::Process(
            "apply_flag_settings request timed out".into()
        )));
        assert!(!is_flag_settings_unsupported(&ProviderError::Process(
            "apply_flag_settings invalid JSON payload".into()
        )));
        assert!(is_flag_settings_unsupported(&ProviderError::Process(
            "unknown control subtype: apply_flag_settings".into()
        )));
    }
}
