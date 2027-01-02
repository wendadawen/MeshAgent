//! Claude Code CLI 驱动适配：基于常驻双向 `stream-json` 与 SDK 控制协议。

mod conn;
mod control;
mod dynamic;
mod gateway_usage;
pub(crate) mod map;
mod probe;
mod pump;
mod quota;
mod result_class;
mod session;
mod steer;
#[cfg(test)]
mod steer_tests;
mod stream;
mod text_output;
mod usage;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::claude::probe::{ClaudeInitCache, run_lightweight_probe};
use crate::claude::quota::ClaudeQuotaCache;
use crate::process::{find_binary, probe_cli_version};
use crate::session_kit::{available_provider_info, unavailable_provider_info};
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

/// 内层总预算严格小于 `ProviderRegistry::MODEL_PROBE_TIMEOUT`（15s），与轻量探针及版本回退共享单一 deadline。
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(12);
const CANDIDATES: &[&str] = &["claude"];

/// Claude Code 厂商驱动。
#[derive(Default)]
pub struct ClaudeDriver {
    quota_cache: Arc<ClaudeQuotaCache>,
    init_cache: Arc<ClaudeInitCache>,
}

impl ClaudeDriver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 通过轻量 `initialize` 探针动态获取模型列表；瞬态失败返回空列表交由 `ProviderRegistry` 保旧标 `stale`。
    async fn detect_models(&self, bin: &std::path::Path) -> (Option<String>, Vec<ModelInfo>) {
        let deadline = tokio::time::Instant::now() + PROBE_TOTAL_TIMEOUT;
        let (version, models) = match run_lightweight_probe(bin, PROBE_TOTAL_TIMEOUT).await {
            Ok(mut snap) => {
                let _ = quota::apply_probe_snapshot(&self.quota_cache, &self.init_cache, &mut snap);
                (snap.version, snap.models)
            }
            Err(_) => (None, Vec::new()),
        };
        let version = match version {
            Some(v) => Some(v),
            None => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    None
                } else {
                    probe_cli_version(bin, remaining).await
                }
            }
        };
        (version, models)
    }
}

const CLAUDE_LABEL: &str = "Claude Code";
const CLAUDE_PROTOCOL: &str = "Stream";

#[async_trait]
impl SessionDriver for ClaudeDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        (CLAUDE_LABEL, CLAUDE_PROTOCOL)
    }

    async fn probe(&self) -> ProviderInfo {
        let Ok(bin) = find_claude_bin() else {
            return unavailable_provider_info(ProviderKind::Claude, CLAUDE_LABEL, CLAUDE_PROTOCOL);
        };
        let (version, models) = self.detect_models(&bin).await;
        let default_model = models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case("sonnet"))
            .or_else(|| models.first())
            .map(|m| m.id.clone());
        available_provider_info(
            ProviderKind::Claude,
            (CLAUDE_LABEL, CLAUDE_PROTOCOL),
            version,
            default_model,
            models,
            true,
            true,
        )
    }

    fn quota_generation(&self) -> u64 {
        self.init_cache.quota_generation()
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_claude_quota(&self.quota_cache, &self.init_cache).await
    }

    async fn invalidate_probe_caches(&self) {
        // 保留已实探的 `suffix_1m_support` 映射直至下次 `initialize` 覆盖，避免刷新窗口期误拼接 `[1m]` 后缀。
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = find_claude_bin()?;
        let (handle, rx) = session::ClaudeSession::open(
            bin,
            spec,
            Arc::clone(&self.quota_cache),
            Arc::clone(&self.init_cache),
        )?;
        Ok((Box::new(handle), rx))
    }
}

fn find_claude_bin() -> Result<PathBuf, ProviderError> {
    find_binary(Some("MESHAGENT_CLAUDE_BIN"), CANDIDATES)
        .ok_or_else(|| ProviderError::Unavailable("未找到 Claude Code CLI (`claude`)".into()))
}

/// 判断模型 ID 是否属于 Haiku 系列（不支持 `[1m]` 上下文窗口后缀）。
pub(super) fn is_claude_haiku_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    lower == "haiku" || lower.contains("claude-haiku")
}

/// 校验 Claude 会话启动/热切参数：拒绝未知 `context_tier`、非法 `effort` 与越界 `auto_compact`（V50-377）。
pub(super) fn validate_claude_tier_and_effort(
    context_tier: Option<&str>,
    effort: Option<&str>,
) -> Result<(), ProviderError> {
    if let Some(tier) = context_tier.map(str::trim).filter(|s| !s.is_empty())
        && !matches!(tier.to_ascii_lowercase().as_str(), "200k" | "1m")
    {
        return Err(ProviderError::InvalidInput(format!(
            "未知的 Claude context_tier 参数值: {tier}"
        )));
    }
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        control::validate_cli_token("effort", eff)?;
        if !matches!(
            eff.to_ascii_lowercase().as_str(),
            "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            return Err(ProviderError::InvalidInput(format!(
                "非法的 Claude effort 参数值: {eff}"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_claude_auto_compact(raw: Option<&str>) -> Result<(), ProviderError> {
    if let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty())
        && crate::auto_compact::parse_claude_launch_auto_compact(Some(val)).is_none()
    {
        return Err(ProviderError::InvalidInput(format!(
            "非法的 Claude auto_compact 参数值: {val}"
        )));
    }
    Ok(())
}

/// 将基础模型 ID 与上下文窗口档位组合为 Claude CLI 接受的线缆模型名。
/// 仅当入参自带 `[1m]`、`init_cache` 实探支持 `[1m]` 变体或未探测时属官方 Sonnet/Opus 族才附加 `[1m]`。
fn claude_wire_model_with_cache(
    model: &str,
    context_tier: Option<&str>,
    init_cache: Option<&ClaudeInitCache>,
) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (base, raw_had_1m) = dynamic::strip_context_suffix(trimmed);
    if base.eq_ignore_ascii_case("default") {
        return "default".to_owned();
    }
    let want_1m = context_tier.is_some_and(|t| t.trim().eq_ignore_ascii_case("1m"));
    if !want_1m || is_claude_haiku_id(base) {
        return base.to_owned();
    }
    let can_append = raw_had_1m
        || init_cache.map_or_else(
            || dynamic::is_official_claude_1m_family(base),
            |cache| cache.supports_1m_suffix(base),
        );
    if can_append {
        format!("{base}[1m]")
    } else {
        base.to_owned()
    }
}

#[cfg(test)]
pub(super) fn claude_wire_model(model: &str, context_tier: Option<&str>) -> String {
    claude_wire_model_with_cache(model, context_tier, None)
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod upgrade_tests;

#[cfg(test)]
#[path = "regression_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod v50_tests;

#[cfg(test)]
mod v50_control_tests;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::claude_wire_model;
    use super::map::ClaudeTurnParser;
    use crate::traits::DriverEvent;

    #[test]
    fn claude_wire_model_appends_and_strips_1m_tier() {
        assert_eq!(claude_wire_model("sonnet", None), "sonnet");
        assert_eq!(claude_wire_model("sonnet", Some("200k")), "sonnet");
        assert_eq!(claude_wire_model("sonnet", Some("1m")), "sonnet[1m]");
        assert_eq!(claude_wire_model("opus[1m]", Some("200k")), "opus");
        assert_eq!(claude_wire_model("opus[1m]", Some("1m")), "opus[1m]");
        assert_eq!(claude_wire_model("haiku", Some("1m")), "haiku");
        assert_eq!(
            claude_wire_model("claude-haiku-4-5", Some("1m")),
            "claude-haiku-4-5"
        );
    }

    #[test]
    fn context_window_matches_bracketed_1m_model_alongside_haiku() {
        // 同轮主模型为 sonnet[1m] 且附带 haiku 小模型调用，message.model 不带 [1m] 仍须命中 1M 上限。
        let mut parser = ClaudeTurnParser::new(None);
        parser.push(&json!({
            "type": "stream_event",
            "event": {
                "type": "message_start",
                "message": {
                    "model": "claude-sonnet-4-6",
                    "usage": { "input_tokens": 12_000, "output_tokens": 1 }
                }
            }
        }));
        let (events, _) = parser.push(&json!({
            "type": "result",
            "usage": { "input_tokens": 12_000, "output_tokens": 50 },
            "modelUsage": {
                "claude-sonnet-4-6[1m]": { "contextWindow": 1_000_000 },
                "claude-haiku-4-5-20251001": { "contextWindow": 200_000 }
            }
        }));
        assert!(matches!(
            events.as_slice(),
            [DriverEvent::ContextUpdated {
                used: 12_001,
                limit: Some(1_000_000),
            }]
        ));

        // 忽略大小写匹配 `[1M]` 后缀，且多模型均不匹配时不得误取无关模型上限。
        parser.reset_turn();
        parser.push(&json!({
            "type": "assistant",
            "message": {
                "id": "m2",
                "model": "claude-opus-4-6",
                "content": [{ "type": "text", "text": "ok" }]
            }
        }));
        let (opus_events, _) = parser.push(&json!({
            "type": "result",
            "modelUsage": {
                "Claude-Opus-4-6[1M]": { "contextWindow": 1_000_000 },
                "claude-haiku-4-5": { "contextWindow": 200_000 }
            }
        }));
        assert!(matches!(
            opus_events.as_slice(),
            [DriverEvent::ContextWindow { limit: 1_000_000 }]
        ));

        parser.reset_turn();
        parser.push(&json!({
            "type": "assistant",
            "message": {
                "id": "m3",
                "model": "claude-other",
                "content": [{ "type": "text", "text": "ok" }]
            }
        }));
        let (miss_events, _) = parser.push(&json!({
            "type": "result",
            "modelUsage": {
                "claude-sonnet-4-6[1m]": { "contextWindow": 1_000_000 },
                "claude-haiku-4-5": { "contextWindow": 200_000 }
            }
        }));
        assert!(miss_events.is_empty());
    }
}
