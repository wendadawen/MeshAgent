//! Claude Code 动态模型/能力发现、零重启 `apply_flag_settings` 热切与企业 MCP 兼容辅助。

use std::collections::HashMap;
use std::path::Path;

use mesh_protocol::ModelInfo;
use serde_json::{Value, json};

use crate::json_util::str_field;
use crate::traits::ProviderError;

const CONTEXT_WINDOW_1M_THRESHOLD: u64 = 1_000_000;

/// 常驻进程已应用的 `effort` 状态：区分未设置、已设具体值与发包中途标脏（无法确认远端状态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum AppliedEffort {
    #[default]
    Unset,
    Set(String),
    Dirty,
}

impl AppliedEffort {
    pub(super) fn from_option(effort: Option<String>) -> Self {
        match effort {
            Some(v) if !v.is_empty() => Self::Set(v),
            _ => Self::Unset,
        }
    }

    pub(super) fn matches(&self, target: Option<&str>) -> bool {
        match (self, target) {
            (Self::Unset, None) => true,
            (Self::Set(cur), Some(want)) => cur == want,
            _ => false,
        }
    }

    #[cfg(test)]
    pub(super) fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Set(s) => Some(s.as_str()),
            Self::Unset | Self::Dirty => None,
        }
    }
}

/// 最近一次已成功应用的目标模型快照，用于延迟 `set_model` 失败后回滚恢复（V50-740）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelTarget {
    pub model: String,
    pub context_tier: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
}

/// 收拢当前目标模型/窗口/强度/快速档/思考模式及存活进程已应用态，避免多把碎片锁并发错位。
#[derive(Default)]
pub(super) struct ClaudeModelState {
    pub revision: u64,
    pub model: String,
    pub context_tier: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub applied_effort: AppliedEffort,
    pub applied_fast: Option<bool>,
    pub applied_thinking: Option<bool>,
    pub applied_model: Option<String>,
    pub last_good_target: Option<ModelTarget>,
}

impl ClaudeModelState {
    pub(super) fn snapshot_target(&self) -> ModelTarget {
        ModelTarget {
            model: self.model.clone(),
            context_tier: self.context_tier.clone(),
            effort: self.effort.clone(),
            fast: self.fast,
            thinking: self.thinking,
        }
    }

    pub(super) fn restore_target(&mut self, target: ModelTarget) {
        self.model = target.model;
        self.context_tier = target.context_tier;
        self.effort = target.effort;
        self.fast = target.fast;
        self.thinking = target.thinking;
    }

    /// 仅当当前目标修订号仍等于本次已验证修订号 `rev` 时更新 `last_good_target`，
    /// 防止并发 `set_model` 切换后被旧握手/热切结果污染回滚基线。
    pub(super) fn mark_target_good_if_rev(&mut self, rev: u64, target: ModelTarget) {
        if self.revision == rev {
            self.last_good_target = Some(target);
        }
    }

    pub(super) fn set_target(
        &mut self,
        model: String,
        context_tier: Option<String>,
        effort: Option<String>,
        fast: bool,
        thinking: bool,
    ) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.model = model;
        self.context_tier = context_tier;
        self.effort = effort;
        self.fast = fast;
        self.thinking = thinking;
        self.revision
    }

    pub(super) fn clear_applied(&mut self) {
        self.applied_effort = AppliedEffort::Unset;
        self.applied_fast = None;
        self.applied_thinking = None;
        self.applied_model = None;
    }

    /// 检查当前存活进程的已应用态是否与目标完全一致（含 `can_apply_flag_settings_live` 边界）。
    pub(super) fn matches_applied(&self, wire_model: &str) -> bool {
        can_apply_flag_settings_live(
            &self.applied_effort,
            self.effort.as_deref(),
            self.applied_thinking,
            self.thinking,
        ) && self.applied_model.as_deref() == Some(wire_model)
            && self.applied_effort.matches(self.effort.as_deref())
            && self.applied_fast == Some(self.fast)
    }
}

/// 在线同步模型与控制参数的结果：`NeedsRestart` 表示需回收常驻进程待下轮按启动参数重建。
pub(super) enum ReconcileOutcome {
    Applied,
    NeedsRestart,
}

/// 从 `initialize` 控制回包提取的账号身份摘要（用于缓存隔离与登出检测，不碰钥匙串）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct InitAccount {
    pub email: Option<String>,
    pub workspace_id: Option<String>,
    pub subscription_type: Option<String>,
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
    };
    if account.email.is_none()
        && account.workspace_id.is_none()
        && account.subscription_type.is_none()
    {
        return None;
    }
    Some(account)
}

pub(super) fn strip_context_suffix(id: &str) -> (&str, bool) {
    let trimmed = id.trim();
    if let Some((head, tail)) = trimmed.rsplit_once('[')
        && let Some(inner) = tail.strip_suffix(']')
        && inner.trim().eq_ignore_ascii_case("1m")
        && !head.trim().is_empty()
    {
        (head.trim(), true)
    } else {
        (trimmed, false)
    }
}

/// 判断基础模型 ID 是否属于明确支持 `[1m]` 线协议后缀的官方 Claude Sonnet/Opus 族（排除自定义网关路径与非 Claude 模型）。
pub(super) fn is_official_claude_1m_family(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains('/') || lower.contains(':') {
        return false;
    }
    lower == "sonnet"
        || lower == "opus"
        || lower.starts_with("claude-sonnet-")
        || lower.starts_with("claude-opus-")
}

fn dedup_efforts(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for eff in items {
        if !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&eff))
        {
            out.push(eff);
        }
    }
    out
}

fn pick_default_effort(efforts: &[String]) -> Option<String> {
    efforts
        .iter()
        .find(|e| e.eq_ignore_ascii_case("high"))
        .cloned()
        .or_else(|| efforts.first().cloned())
}

/// 从 `initialize` 回包同时解析模型目录与各模型的 `[1m]` 线协议后缀支持映射。
///
/// 规则：
/// - 仅当 `initialize` 实际探测到 `[1m]` 变体（或未枚举 `[1m]` 变体时的非 ≥1M 官方 Sonnet/Opus 200k 模型）才暴露 `["200k", "1m"]` 并允许改写 `[1m]` 后缀；
/// - 自定义网关模型与原生单档 `≥1M` 模型保持单档窗口与原 ID 直传。
pub(super) fn parse_initialize_models_with_1m_map(
    init: &Value,
) -> (Vec<ModelInfo>, HashMap<String, bool>) {
    let payload = unwrap_control_payload(init);
    let Some(items) = payload.get("models").and_then(Value::as_array) else {
        return (Vec::new(), HashMap::new());
    };
    struct Acc {
        info: ModelInfo,
        resolved_bases: Vec<String>,
        saw_1m_variant: bool,
        saw_base: bool,
        max_base_ctx: u64,
    }

    let mut accs: Vec<Acc> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    let mut any_1m_variant_in_init = false;

    for item in items {
        let raw_value = str_field(item, "value").unwrap_or("").trim();
        if raw_value.is_empty() || raw_value.eq_ignore_ascii_case("default") {
            continue;
        }
        let (base_id, value_is_1m) = strip_context_suffix(raw_value);
        if base_id.is_empty() {
            continue;
        }
        let (resolved_base, resolved_is_1m) = str_field(item, "resolvedModel")
            .map(strip_context_suffix)
            .unwrap_or(("", false));
        let has_1m_variant = value_is_1m || resolved_is_1m;
        any_1m_variant_in_init |= has_1m_variant;
        let ctx_window = item
            .get("contextWindow")
            .or_else(|| item.get("context_window"))
            .or_else(|| item.get("maxContextTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let reported_efforts: Vec<String> = item
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|arr| {
                dedup_efforts(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                )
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
        let default_effort = pick_default_effort(&efforts);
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
            let acc = &mut accs[idx];
            acc.saw_1m_variant |= has_1m_variant;
            if !has_1m_variant {
                acc.saw_base = true;
                acc.max_base_ctx = acc.max_base_ctx.max(ctx_window);
                // 基础模型晚于 [1m] 变体到达时，使用基础模型展示名覆盖 "(1M)" 标签。
                acc.info.label = label;
            }
            if !resolved_base.is_empty() {
                acc.resolved_bases.push(resolved_base.to_ascii_lowercase());
            }
            if !efforts.is_empty() {
                for eff in efforts {
                    if !acc
                        .info
                        .efforts
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(&eff))
                    {
                        acc.info.efforts.push(eff);
                    }
                }
                acc.info.default_effort = pick_default_effort(&acc.info.efforts);
            }
            acc.info.supports_fast |= supports_fast;
            acc.info.supports_thinking |= supports_thinking;
            continue;
        }

        index_by_id.insert(key, accs.len());
        let mut resolved_bases = Vec::new();
        if !resolved_base.is_empty() {
            resolved_bases.push(resolved_base.to_ascii_lowercase());
        }
        accs.push(Acc {
            info: ModelInfo {
                id: base_id.to_owned(),
                label,
                efforts,
                default_effort,
                supports_fast,
                supports_thinking,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            },
            resolved_bases,
            saw_1m_variant: has_1m_variant,
            saw_base: !has_1m_variant,
            max_base_ctx: if has_1m_variant { 0 } else { ctx_window },
        });
    }

    let mut suffix_map = HashMap::new();
    let mut models = Vec::with_capacity(accs.len());
    for mut acc in accs {
        let key = acc.info.id.to_ascii_lowercase();
        let is_haiku = super::is_claude_haiku_id(&key);
        let official_dual = !is_haiku
            && !any_1m_variant_in_init
            && is_official_claude_1m_family(&key)
            && acc.max_base_ctx > 0
            && acc.max_base_ctx < CONTEXT_WINDOW_1M_THRESHOLD;
        let allow_1m_suffix = !is_haiku && (acc.saw_1m_variant || official_dual);

        let (tiers, default_tier) = if allow_1m_suffix {
            let def = if acc.saw_base && acc.max_base_ctx < CONTEXT_WINDOW_1M_THRESHOLD {
                "200k"
            } else {
                "1m"
            };
            (vec!["200k".into(), "1m".into()], Some(def.into()))
        } else if acc.max_base_ctx >= CONTEXT_WINDOW_1M_THRESHOLD {
            (vec!["1m".into()], Some("1m".into()))
        } else if acc.max_base_ctx > 0 {
            (vec!["200k".into()], Some("200k".into()))
        } else {
            (Vec::new(), None)
        };
        acc.info.context_tiers = tiers;
        acc.info.default_context_tier = default_tier;

        let authoritative = allow_1m_suffix
            || is_haiku
            || acc.max_base_ctx >= CONTEXT_WINDOW_1M_THRESHOLD
            || any_1m_variant_in_init
            || !is_official_claude_1m_family(&key);
        if authoritative {
            suffix_map.insert(key, allow_1m_suffix);
            for res_base in acc.resolved_bases {
                suffix_map.entry(res_base).or_insert(allow_1m_suffix);
            }
        }
        models.push(acc.info);
    }
    (models, suffix_map)
}

/// 从 Claude Code `initialize` 控制回包解析真实模型列表与能力（含自定义网关模型）。
#[cfg(test)]
pub(super) fn parse_initialize_models(init: &Value) -> Vec<ModelInfo> {
    parse_initialize_models_with_1m_map(init).0
}

/// 判定是否可以通过 `apply_flag_settings` 原地热切而无需重启常驻进程。
/// - 切换 `alwaysThinkingEnabled` 必须重启进程；
/// - 将 `effort` 从显式值或未明脏态清空为 `None`（恢复用户 settings 默认）必须重启进程。
pub(super) fn can_apply_flag_settings_live(
    applied_effort: &AppliedEffort,
    next_effort: Option<&str>,
    applied_thinking: Option<bool>,
    next_thinking: bool,
) -> bool {
    if let Some(prev_thinking) = applied_thinking
        && prev_thinking != next_thinking
    {
        return false;
    }
    !(next_effort.is_none() && !matches!(applied_effort, AppliedEffort::Unset))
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

/// 构造 `apply_flag_settings` 控制请求体，显式输出布尔 `fastMode` 以覆盖用户全局配置。
pub(super) fn build_flag_settings_request(effort: Option<&str>, fast: bool) -> Value {
    let mut settings = serde_json::Map::new();
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        settings.insert("effortLevel".into(), Value::String(eff.to_owned()));
    }
    settings.insert("fastMode".into(), Value::Bool(fast));
    json!({
        "subtype": "apply_flag_settings",
        "settings": settings,
    })
}

/// 构造启动 `--settings` JSON：关闭沙箱并显式输出 `fastMode`、`alwaysThinkingEnabled` 及按需的 Prompt Cache TTL。
pub(super) fn build_launch_settings_json(
    fast: bool,
    thinking: bool,
    cache_ttl: Option<mesh_protocol::ClaudeCacheTtlConfig>,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("sandbox".into(), json!({ "enabled": false }));
    obj.insert("fastMode".into(), Value::Bool(fast));
    obj.insert("alwaysThinkingEnabled".into(), Value::Bool(thinking));
    if let Some(cfg) = cache_ttl {
        if let Some(ttl) = cfg.main.as_cli_str() {
            obj.insert("promptCacheTtl".into(), Value::String(ttl.to_owned()));
        }
        if let Some(ttl) = cfg.subagent.as_cli_str() {
            obj.insert(
                "subagentPromptCacheTtl".into(),
                Value::String(ttl.to_owned()),
            );
        }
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

pub(super) fn has_managed_mcp_config() -> bool {
    Path::new(managed_mcp_config_path()).exists()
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

        let init_no_ctx = json!({
            "models": [{ "value": "custom-model", "displayName": "Custom", "supportsEffort": true, "supportedEffortLevels": ["high"] }]
        });
        let no_ctx = parse_initialize_models(&init_no_ctx);
        assert_eq!(no_ctx.len(), 1);
        assert!(no_ctx[0].context_tiers.is_empty() && no_ctx[0].default_context_tier.is_none());
    }

    #[test]
    fn flag_settings_unsupported_ignores_generic_errors_mentioning_method_name() {
        for msg in [
            "apply_flag_settings request timed out",
            "apply_flag_settings invalid JSON payload",
        ] {
            assert!(!is_flag_settings_unsupported(&ProviderError::Process(
                msg.into()
            )));
        }
        assert!(is_flag_settings_unsupported(&ProviderError::Process(
            "unknown control subtype: apply_flag_settings".into()
        )));
    }
}
