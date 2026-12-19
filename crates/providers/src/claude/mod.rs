//! Claude Code CLI 驱动适配：基于常驻双向 `stream-json` 与 SDK 控制协议。

mod conn;
mod control;
mod dynamic;
mod map;
mod probe;
mod pump;
mod quota;
mod result_class;
mod session;
mod stream;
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
use crate::session_kit::unavailable_provider_info;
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
            Ok(snap) => {
                if self.init_cache.record_account(snap.account.as_ref()) {
                    self.quota_cache.clear();
                }
                if snap.usage_ok {
                    self.quota_cache.set_overage_name(snap.overage_name);
                    self.quota_cache.record_buckets(snap.usage_buckets);
                }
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
        ProviderInfo {
            kind: ProviderKind::Claude,
            label: CLAUDE_LABEL.into(),
            protocol: CLAUDE_PROTOCOL.into(),
            available: true,
            version,
            default_model,
            models,
            native_steer: false,
            native_compact: true,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Claude),
            stale: None,
            checked_at: None,
        }
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_claude_quota(&self.quota_cache, &self.init_cache).await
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

/// 将基础模型 ID 与上下文窗口档位组合为 Claude CLI 接受的线缆模型名（如 `sonnet` / `sonnet[1m]`）。
pub(super) fn claude_wire_model(model: &str, context_tier: Option<&str>) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed
        .split_once('[')
        .map(|(head, _)| head.trim())
        .unwrap_or(trimmed);
    let want_1m = context_tier.is_some_and(|t| t.trim().eq_ignore_ascii_case("1m"));
    if want_1m && !base.eq_ignore_ascii_case("haiku") {
        format!("{base}[1m]")
    } else {
        base.to_owned()
    }
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod upgrade_tests;

#[cfg(test)]
mod tests {
    use super::claude_wire_model;

    #[test]
    fn claude_wire_model_appends_and_strips_1m_tier() {
        assert_eq!(claude_wire_model("sonnet", None), "sonnet");
        assert_eq!(claude_wire_model("sonnet", Some("200k")), "sonnet");
        assert_eq!(claude_wire_model("sonnet", Some("1m")), "sonnet[1m]");
        assert_eq!(claude_wire_model("opus[1m]", Some("200k")), "opus");
        assert_eq!(claude_wire_model("opus[1m]", Some("1m")), "opus[1m]");
        assert_eq!(claude_wire_model("haiku", Some("1m")), "haiku");
    }
}
