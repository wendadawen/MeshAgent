//! Cursor CLI 驱动适配：复用标准 ACP 常驻会话引擎（`agent acp`）。

mod models;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mesh_protocol::{ProviderInfo, ProviderKind, SlashCommand};
use tokio::sync::{Mutex, mpsc};

use crate::acp::{AcpAdapter, AcpDriver};
use crate::process::{find_binary, first_non_empty_line, run_short};
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["agent", "cursor-agent"];

/// Cursor 厂商驱动（内部委托给标准 ACP 常驻引擎）。
pub struct CursorDriver(AcpDriver<CursorAdapter>);

struct CachedProbe {
    at: Instant,
    info: ProviderInfo,
}

struct CursorAdapter {
    probe_cache: Mutex<Option<CachedProbe>>,
}

impl CursorDriver {
    pub fn new() -> Self {
        Self(AcpDriver::from_adapter(CursorAdapter {
            probe_cache: Mutex::new(None),
        }))
    }
}

impl Default for CursorDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SessionDriver for CursorDriver {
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
}

#[async_trait]
impl AcpAdapter for CursorAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    async fn probe(&self) -> ProviderInfo {
        if let Some(cached) = self.probe_cache.lock().await.as_ref()
            && cached.at.elapsed() < PROBE_CACHE_TTL
        {
            return cached.info.clone();
        }
        let info = probe_cursor_cli().await;
        if info.available {
            *self.probe_cache.lock().await = Some(CachedProbe {
                at: Instant::now(),
                info: info.clone(),
            });
        }
        info
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES)
            .ok_or_else(|| ProviderError::Unavailable("未找到 Cursor CLI (`agent`)".into()))?;
        // 显式关闭沙箱，避免用户本机配置开启后与其余三家行为不一致。
        let args = ["--sandbox", "disabled", "acp"];
        Ok((bin, args.iter().map(|s| (*s).to_string()).collect()))
    }
}

async fn probe_cursor_cli() -> ProviderInfo {
    let Some(bin) = find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES) else {
        return ProviderInfo {
            kind: ProviderKind::Cursor,
            label: "Cursor CLI".into(),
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
    let found_models = match run_short(&bin, &["models"], None, &[], PROBE_CMD_TIMEOUT).await {
        Ok(out) if out.success => models::parse_models_output(&out.stdout),
        _ => Vec::new(),
    };
    ProviderInfo {
        kind: ProviderKind::Cursor,
        label: "Cursor CLI".into(),
        available: true,
        version,
        default_model: models::pick_default_model(&found_models)
            .or_else(|| Some("grok-4.7".into())),
        models: found_models,
    }
}

#[cfg(test)]
mod tests {
    use crate::traits::SessionDriver;

    use super::*;

    #[test]
    fn slash_commands_include_compact() {
        let driver = CursorDriver::new();
        assert!(driver.slash_commands().iter().any(|c| c.name == "/compact"));
    }
}
