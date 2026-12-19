//! Antigravity (`agy`) CLI 驱动适配：直接复用标准 ACP 常驻会话引擎（`agy acp`）。

mod probe_cache;
mod quota;

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, ModelInfo, ProviderInfo, ProviderKind};
use serde_json::{Value, json};

use crate::acp::map::version_at_least;
use crate::acp::models::{sort_efforts, split_effort};
use crate::acp::{AcpAdapter, AcpDriver, AcpModel};
use crate::agy::probe_cache::{BinaryFingerprint, CachedProbe, ProbeCache, agy_launch_env};
use crate::agy::quota::AgyQuotaCache;
use crate::process::{find_binary, probe_cli_version, run_short, strip_noise};
use crate::session_kit::unavailable_provider_info;
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};
use tokio::sync::mpsc;

/// 内层超时严格小于 `ProviderRegistry::MODEL_PROBE_TIMEOUT`（15s），防止外层强杀截断冷却记账。
const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(12);
const CANDIDATES: &[&str] = &["agy"];
/// `agy >= 1.5.0` 支持运行中直接发送新的 `session/prompt` 做原生插话。
const NATIVE_STEER_MIN_VERSION: (u32, u32, u32) = (1, 5, 0);
/// `agy >= 1.5.26` 默认懒加载客户端 MCP，需通过 `_meta.antigravity.eagerMcpServers` 直出工具。
const EAGER_MCP_MIN_VERSION: (u32, u32, u32) = (1, 5, 26);

const AGY_LABEL: &str = "Antigravity CLI";
const AGY_PROTOCOL: &str = "ACP";

/// Antigravity 厂商驱动（内部委托给标准 ACP 常驻引擎）。
pub struct AgyDriver(AcpDriver);

impl AgyDriver {
    pub fn new() -> Self {
        Self(AcpDriver::from_adapter(AgyAdapter::default()))
    }
}

impl Default for AgyDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SessionDriver for AgyDriver {
    fn kind(&self) -> ProviderKind {
        self.0.kind()
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        self.0.display_meta()
    }

    async fn invalidate_probe_caches(&self) {
        self.0.invalidate_probe_caches().await;
    }

    async fn probe(&self) -> ProviderInfo {
        self.0.probe().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        self.0.probe_quota().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.0.open(spec).await
    }
}

#[derive(Default)]
struct AgyAdapter {
    probe_cache: ProbeCache,
    quota_cache: AgyQuotaCache,
}

pub(super) fn find_agy_bin() -> Option<PathBuf> {
    find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES)
}

#[async_trait]
impl AcpAdapter for AgyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    fn display_meta(&self) -> (&'static str, &'static str) {
        (AGY_LABEL, AGY_PROTOCOL)
    }

    async fn invalidate_probe_caches(&self) {
        self.probe_cache.clear().await;
        self.quota_cache.clear().await;
    }

    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
        probe_agy_cli(&self.probe_cache).await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_agy_quota(&self.quota_cache).await
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_agy_bin()
            .ok_or_else(|| ProviderError::Unavailable("未找到 Antigravity CLI (`agy`)".into()))?;
        Ok((bin, vec!["acp".to_string()]))
    }

    fn launch_env(&self) -> Vec<(String, String)> {
        agy_launch_env()
    }

    fn session_meta(
        &self,
        init_result: &Value,
        mcp_servers: &[ExternalMcpServer],
    ) -> Option<Value> {
        build_agy_session_meta(init_result, mcp_servers)
    }

    fn supports_native_steer(&self, init_result: &Value) -> bool {
        let version = init_result
            .pointer("/agentInfo/version")
            .and_then(Value::as_str);
        version_at_least(version, NATIVE_STEER_MIN_VERSION)
    }
}

pub(crate) fn build_agy_session_meta(
    init_result: &Value,
    mcp_servers: &[ExternalMcpServer],
) -> Option<Value> {
    if mcp_servers.is_empty() {
        return None;
    }
    let version = init_result
        .pointer("/agentInfo/version")
        .and_then(Value::as_str);
    if !version_at_least(version, EAGER_MCP_MIN_VERSION) {
        return None;
    }
    let names: Vec<&str> = mcp_servers
        .iter()
        .map(|s| s.name.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() {
        return None;
    }
    Some(json!({ "antigravity": { "eagerMcpServers": names } }))
}

async fn probe_agy_cli(probe_cache: &ProbeCache) -> (ProviderInfo, Vec<AcpModel>) {
    let Some(bin) = find_agy_bin() else {
        return (
            unavailable_provider_info(ProviderKind::Agy, AGY_LABEL, AGY_PROTOCOL),
            Vec::new(),
        );
    };
    let cached = if let Some(fp) = BinaryFingerprint::from_path(&bin) {
        probe_cache
            .get_or_probe(&fp, || probe_agy_uncached(bin.clone()))
            .await
    } else {
        probe_agy_uncached(bin).await
    };
    let default_model = cached.models.first().map(|m| m.id.clone());
    let native_steer = version_at_least(cached.version.as_deref(), NATIVE_STEER_MIN_VERSION);
    (
        ProviderInfo {
            kind: ProviderKind::Agy,
            label: AGY_LABEL.into(),
            protocol: AGY_PROTOCOL.into(),
            available: true,
            version: cached.version,
            default_model,
            models: cached.models,
            native_steer,
            native_compact: true,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Agy),
            stale: None,
            checked_at: None,
        },
        cached.raw_models,
    )
}

async fn probe_agy_uncached(bin: PathBuf) -> CachedProbe {
    let (version, models_res) = tokio::join!(
        probe_cli_version(&bin, PROBE_CMD_TIMEOUT),
        run_short(&bin, &["models"], PROBE_CMD_TIMEOUT),
    );
    let (models, raw_models) = match models_res {
        Ok(out) if out.success => parse_agy_models_output(&out.stdout),
        _ => (Vec::new(), Vec::new()),
    };
    CachedProbe {
        version,
        models,
        raw_models,
    }
}

/// 单遍解析 `agy models` 制表符输出，同时生成聚合模型族与原始 ACP 模型清单。
fn parse_agy_models_output(raw: &str) -> (Vec<ModelInfo>, Vec<AcpModel>) {
    let mut families: Vec<ModelInfo> = Vec::new();
    let mut raw_models: Vec<AcpModel> = Vec::new();
    for line in strip_noise(raw).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Fetching") {
            continue;
        }
        let Some((id, label)) = trimmed.split_once('\t') else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || id.chars().any(char::is_whitespace) {
            continue;
        }
        let label = label.trim();
        raw_models.push(AcpModel {
            id: id.to_owned(),
            name: label.to_owned(),
        });
        let (family, effort) = split_effort(id);
        let effort = effort.map(str::to_owned);
        if let Some(existing) = families.iter_mut().find(|item| item.id == family) {
            if let Some(eff) = effort
                && !existing.efforts.iter().any(|e| e == &eff)
            {
                existing.efforts.push(eff);
            }
            continue;
        }
        let clean_label = strip_paren_effort(label, effort.as_deref(), family);
        families.push(ModelInfo {
            id: family.to_owned(),
            label: clean_label,
            efforts: effort.into_iter().collect(),
            default_effort: None,
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
            context_tiers: Vec::new(),
            default_context_tier: None,
        });
    }
    for model in &mut families {
        sort_efforts(&mut model.efforts);
        model.default_effort = if model.efforts.iter().any(|e| e == "high") {
            Some("high".into())
        } else {
            model.efforts.first().cloned()
        };
    }
    (families, raw_models)
}

fn strip_paren_effort(label: &str, effort: Option<&str>, fallback: &str) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    if let Some(eff) = effort
        && let Some((head, tail)) = trimmed.rsplit_once(" (")
        && let Some(inner) = tail.strip_suffix(')')
        && inner.eq_ignore_ascii_case(eff)
        && !head.trim().is_empty()
    {
        return head.trim().to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_tab_separated_agy_models_into_families() {
        let raw = "Fetching available models...\n\
                   gemini-4-neon-high\tGemini 4 Neon (High)\n\
                   gemini-4-neon-medium\tGemini 4 Neon (Medium)\n\
                   gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n\
                   gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
                   claude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let (models, raw_models) = parse_agy_models_output(raw);
        assert_eq!(raw_models.len(), 5);
        assert_eq!(models.len(), 4);
        assert_eq!(models[0].id, "gemini-4-neon");
        assert_eq!(models[0].label, "Gemini 4 Neon");
        assert_eq!(models[0].efforts, vec!["medium", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(models[1].label, "Orchestrator (Neon)");
        assert_eq!(models[2].label, "Orchestrator (Carbon)");
        assert_eq!(models[3].id, "claude-opus-5-5");
    }
}
