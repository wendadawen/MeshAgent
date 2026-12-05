//! Antigravity (`agy`) CLI 驱动适配：直接复用标准 ACP 常驻会话引擎（`agy acp`）。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind, SlashCommand};
use tokio::sync::{Mutex, mpsc};

use crate::acp::{AcpAdapter, AcpDriver};
use crate::process::{find_binary, first_non_empty_line, run_short, shell_quote, strip_noise};
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["agy"];

/// Antigravity 厂商驱动（内部委托给标准 ACP 常驻引擎）。
pub struct AgyDriver(AcpDriver<AgyAdapter>);

struct CachedProbe {
    at: Instant,
    info: ProviderInfo,
}

struct AgyAdapter {
    probe_cache: Mutex<Option<CachedProbe>>,
}

impl AgyDriver {
    pub fn new() -> Self {
        Self(AcpDriver::from_adapter(AgyAdapter {
            probe_cache: Mutex::new(None),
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

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.0.open(spec).await
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        self.0.slash_commands()
    }

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        self.0.resume_command(external_id, cwd)
    }
}

#[async_trait]
impl AcpAdapter for AgyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> ProviderInfo {
        if let Some(cached) = self.probe_cache.lock().await.as_ref()
            && cached.at.elapsed() < PROBE_CACHE_TTL
        {
            return cached.info.clone();
        }
        let info = probe_agy_cli().await;
        if info.available {
            *self.probe_cache.lock().await = Some(CachedProbe {
                at: Instant::now(),
                info: info.clone(),
            });
        }
        info
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES)
            .ok_or_else(|| ProviderError::Unavailable("未找到 Antigravity CLI (`agy`)".into()))?;
        Ok((bin, vec!["acp".to_string()]))
    }

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        Some(format!(
            "cd {} && agy --resume {}",
            shell_quote(cwd),
            shell_quote(external_id)
        ))
    }
}

async fn probe_agy_cli() -> ProviderInfo {
    let Some(bin) = find_binary(Some("MESHAGENT_AGY_BIN"), CANDIDATES) else {
        return ProviderInfo {
            kind: ProviderKind::Agy,
            label: "Antigravity CLI".into(),
            available: false,
            version: None,
            default_model: None,
            models: Vec::new(),
        };
    };
    let version = match run_short(&bin, &["--version"], None, &[], PROBE_CMD_TIMEOUT).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    };
    let models = match run_short(&bin, &["models"], None, &[], PROBE_CMD_TIMEOUT).await {
        Ok(out) if out.success => parse_agy_models(&out.stdout),
        _ => Vec::new(),
    };
    let default_model = models.first().map(|m| m.id.clone());
    ProviderInfo {
        kind: ProviderKind::Agy,
        label: "Antigravity CLI".into(),
        available: true,
        version,
        default_model,
        models,
    }
}

fn parse_agy_models(raw: &str) -> Vec<ModelInfo> {
    let mut models = Vec::new();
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
        let label = if label.is_empty() { id } else { label };
        if !models.iter().any(|item: &ModelInfo| item.id == id) {
            models.push(ModelInfo {
                id: id.to_string(),
                label: label.to_string(),
            });
        }
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tab_separated_agy_models() {
        let raw = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let models = parse_agy_models(raw);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-4-neon-high");
        assert_eq!(models[0].label, "Gemini 4 Neon (High)");
        assert_eq!(models[1].id, "claude-opus-5-5-high");
    }

    #[test]
    fn resume_command_quotes_shell_args() {
        let driver = AgyDriver::new();
        assert_eq!(
            driver.resume_command("conv-1", "/tmp/a'b").as_deref(),
            Some(r"cd '/tmp/a'\''b' && agy --resume 'conv-1'")
        );
    }
}
