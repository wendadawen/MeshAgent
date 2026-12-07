//! Antigravity (`agy`) CLI 驱动适配：直接复用标准 ACP 常驻会话引擎（`agy acp`）。

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use tokio::sync::{Mutex, mpsc};

use crate::acp::{AcpAdapter, AcpDriver, AcpModel};
use crate::process::{find_binary, first_non_empty_line, run_short, strip_noise};
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["agy"];
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Antigravity 厂商驱动（内部委托给标准 ACP 常驻引擎）。
pub struct AgyDriver(AcpDriver<AgyAdapter>);

struct AgyAdapter {
    raw_models: Mutex<Vec<AcpModel>>,
}

impl AgyDriver {
    pub fn new() -> Self {
        Self(AcpDriver::from_adapter(AgyAdapter {
            raw_models: Mutex::new(Vec::new()),
        }))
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

    async fn probe(&self) -> ProviderInfo {
        self.0.probe().await
    }

    async fn probe_with_env(&self, extra_env: &[(String, String)]) -> ProviderInfo {
        self.0.probe_with_env(extra_env).await
    }

    async fn open(
        &self,
        mut spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        if let Some(limit) = spec
            .auto_compact
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            spec.env
                .push(("AGY_CLI_AUTO_COMPACT_OVERRIDE".into(), limit.to_owned()));
        }
        self.0.open(spec).await
    }
}

#[async_trait]
impl AcpAdapter for AgyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> ProviderInfo {
        self.probe_with_env(&[]).await
    }

    async fn probe_with_env(&self, extra_env: &[(String, String)]) -> ProviderInfo {
        let (info, raw) = probe_agy_cli(extra_env).await;
        if !raw.is_empty() {
            *self.raw_models.lock().await = raw;
        }
        info
    }

    async fn cached_models(&self) -> Vec<AcpModel> {
        self.raw_models.lock().await.clone()
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES)
            .ok_or_else(|| ProviderError::Unavailable("未找到 Antigravity CLI (`agy`)".into()))?;
        Ok((bin, vec!["acp".to_string()]))
    }

    fn native_compact(&self) -> bool {
        true
    }
}

async fn probe_agy_cli(extra_env: &[(String, String)]) -> (ProviderInfo, Vec<AcpModel>) {
    let Some(bin) = find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES) else {
        return (
            ProviderInfo {
                kind: ProviderKind::Agy,
                label: "Antigravity CLI".into(),
                available: false,
                version: None,
                default_model: None,
                models: Vec::new(),
            },
            Vec::new(),
        );
    };
    let version = match run_short(&bin, &["--version"], None, extra_env, PROBE_CMD_TIMEOUT).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    };
    let (models, raw_models) =
        match run_short(&bin, &["models"], None, extra_env, PROBE_CMD_TIMEOUT).await {
            Ok(out) if out.success => (
                parse_agy_models(&out.stdout),
                parse_raw_agy_models(&out.stdout),
            ),
            _ => (Vec::new(), Vec::new()),
        };
    let default_model = models.first().map(|m| m.id.clone());
    (
        ProviderInfo {
            kind: ProviderKind::Agy,
            label: "Antigravity CLI".into(),
            available: true,
            version,
            default_model,
            models,
        },
        raw_models,
    )
}

fn parse_raw_agy_models(raw: &str) -> Vec<AcpModel> {
    strip_noise(raw)
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("Fetching") {
                return None;
            }
            let (id, label) = trimmed.split_once('\t')?;
            let id = id.trim();
            if id.is_empty() || id.chars().any(char::is_whitespace) {
                return None;
            }
            Some(AcpModel {
                id: id.to_owned(),
                name: label.trim().to_owned(),
            })
        })
        .collect()
}

/// 将 `agy models` 的制表符输出聚合为模型族 + 推理强度列表。
fn parse_agy_models(raw: &str) -> Vec<ModelInfo> {
    let mut families: Vec<ModelInfo> = Vec::new();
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
        let (family, effort) = split_effort(id);
        if let Some(existing) = families.iter_mut().find(|item| item.id == family) {
            if let Some(eff) = effort
                && !existing.efforts.iter().any(|e| e == &eff)
            {
                existing.efforts.push(eff);
            }
            continue;
        }
        let label = strip_paren_effort(label.trim(), effort.as_deref(), &family);
        families.push(ModelInfo {
            id: family,
            label,
            efforts: effort.into_iter().collect(),
            default_effort: None,
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
        });
    }
    for model in &mut families {
        model
            .efforts
            .sort_by_key(|e| EFFORTS.iter().position(|x| x == e).unwrap_or(99));
        model.default_effort = if model.efforts.iter().any(|e| e == "high") {
            Some("high".into())
        } else {
            model.efforts.first().cloned()
        };
    }
    families
}

fn split_effort(id: &str) -> (String, Option<String>) {
    for eff in EFFORTS {
        let suffix = format!("-{eff}");
        if let Some(base) = id.strip_suffix(&suffix)
            && !base.is_empty()
        {
            return (base.to_string(), Some((*eff).to_string()));
        }
    }
    (id.to_string(), None)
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
        let models = parse_agy_models(raw);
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
