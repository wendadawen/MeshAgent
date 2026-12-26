//! 厂商模型能力探测与参数规范化（建会话、切模型、切换 Agent 与协作派工共用唯一规则）。

use mesh_protocol::{ModelInfo, ModelSelection, ProviderInfo, ProviderKind};
use mesh_providers::ProviderRegistry;

use crate::sessions::SessionError;

/// 经厂商能力裁剪后的最终模型参数（`model` 必为非空具体模型 ID）。
pub(in crate::sessions) struct ResolvedModel {
    pub model: String,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

/// 校验传入底层 CLI 的模型/推理强度/档位参数：拒绝以 `-` 开头或含任意控制字符的取值，防止 CLI 选项注入。
fn is_safe_cli_token(value: &str) -> bool {
    !value.starts_with('-') && !value.chars().any(char::is_control)
}

pub(super) fn validate_optional_cli_token(
    label: &str,
    raw: Option<&str>,
) -> Result<(), SessionError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    if raw.chars().any(char::is_control) || raw.trim().starts_with('-') {
        return Err(SessionError::InvalidInput(format!(
            "{label}参数不能以 '-' 开头或包含控制字符"
        )));
    }
    Ok(())
}

/// 探测厂商可用性并解析规范化后的模型参数，供新建会话与切换 Agent 共享。
pub(in crate::sessions) async fn resolve_provider_model(
    providers: &ProviderRegistry,
    provider: ProviderKind,
    selection: ModelSelection,
) -> Result<ResolvedModel, SessionError> {
    let ModelSelection {
        model,
        effort,
        fast,
        thinking,
        context_tier,
    } = selection;
    validate_optional_cli_token("模型", model.as_deref())?;
    validate_optional_cli_token("推理强度", effort.as_deref())?;
    validate_optional_cli_token("上下文档位", context_tier.as_deref())?;
    let probe = providers
        .probe_one(provider)
        .await
        .ok_or_else(|| SessionError::Provider(format!("未注册厂商: {}", provider.as_str())))?;
    if !probe.available {
        return Err(SessionError::Provider(format!(
            "{} CLI 当前不可用，请先确认已安装",
            probe.label
        )));
    }
    let model_explicit = model
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let model = match model {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => probe
            .default_model
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
    };
    validate_optional_cli_token("模型", Some(&model))?;
    let (effort, fast, thinking, context_tier) = normalize_model_params(
        &probe,
        &model,
        effort,
        fast,
        thinking,
        context_tier,
        model_explicit,
    );
    Ok(ResolvedModel {
        model,
        effort,
        fast,
        thinking,
        context_tier,
    })
}

/// 按目标模型真实能力裁剪 `effort`/`fast`/`thinking`/`context_tier`（建会话、切模型与协作派工共用唯一规则）。
pub fn normalize_model_options(
    info: &ModelInfo,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
    model_explicit: bool,
) -> (Option<String>, bool, bool, Option<String>) {
    let cleaned_effort = effort
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty());
    let norm_effort = if info.efforts.is_empty() {
        None
    } else if let Some(eff) = cleaned_effort
        && info.efforts.iter().any(|x| x == &eff)
    {
        Some(eff)
    } else {
        info.default_effort.clone()
    };
    let norm_fast = info.supports_fast && fast;
    let norm_thinking = if !info.supports_thinking {
        false
    } else if !model_explicit {
        thinking || info.default_thinking
    } else {
        thinking
    };
    let cleaned_tier = context_tier
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let norm_tier = if info.context_tiers.is_empty() {
        None
    } else if let Some(tier) = cleaned_tier
        && info
            .context_tiers
            .iter()
            .any(|x| x.eq_ignore_ascii_case(&tier))
    {
        Some(tier)
    } else {
        info.default_context_tier.clone()
    };
    (norm_effort, norm_fast, norm_thinking, norm_tier)
}

/// 按目标模型的真实能力清单裁剪 `effort`/`fast`/`thinking`/`context_tier`，杜绝跨模型泄漏或落盘驱动不支持的参数。
pub(in crate::sessions) fn normalize_model_params(
    probe: &ProviderInfo,
    model: &str,
    effort: Option<String>,
    fast: bool,
    thinking: bool,
    context_tier: Option<String>,
    model_explicit: bool,
) -> (Option<String>, bool, bool, Option<String>) {
    if let Some(info) = probe.models.iter().find(|m| m.id == model) {
        return normalize_model_options(info, effort, fast, thinking, context_tier, model_explicit);
    }
    let cleaned_effort = effort
        .filter(|e| !e.chars().any(char::is_control))
        .map(|e| e.trim().to_owned())
        .filter(|e| !e.is_empty() && is_safe_cli_token(e));
    let cleaned_tier = context_tier
        .filter(|t| !t.chars().any(char::is_control))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty() && is_safe_cli_token(t));
    (cleaned_effort, fast, thinking, cleaned_tier)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dash_prefixed_and_control_char_cli_tokens() {
        for bad in ["--flag", " -p", "model\n--evil", "high\x00", "\tlow"] {
            assert!(validate_optional_cli_token("模型", Some(bad)).is_err());
        }
        for good in ["claude-sonnet-4-5", "  gpt-5  ", "high", "200k", "   "] {
            assert!(validate_optional_cli_token("模型", Some(good)).is_ok());
        }
    }

    #[test]
    fn normalize_unknown_model_drops_unsafe_effort_and_tier() {
        let probe = ProviderInfo {
            kind: ProviderKind::Claude,
            label: "Claude".into(),
            available: true,
            version: None,
            protocol: "test".into(),
            models: vec![],
            default_model: None,
            auto_compact: mesh_protocol::AutoCompactSpec::FixedDefault {
                default_label: String::new(),
            },
            native_steer: false,
            native_compact: false,
            stale: None,
            checked_at: None,
        };
        let (eff, _, _, tier) = normalize_model_params(
            &probe,
            "custom-model",
            Some("--effort-flag".into()),
            false,
            false,
            Some("1m\n--bad".into()),
            true,
        );
        assert_eq!((eff, tier), (None, None));
    }
}
