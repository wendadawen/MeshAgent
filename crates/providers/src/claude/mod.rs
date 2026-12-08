//! Claude Code CLI 驱动适配：基于常驻双向 `stream-json` 与 SDK 控制协议。

mod conn;
mod control;
mod map;
mod quota;
mod session;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use tokio::sync::mpsc;

use crate::claude::quota::ClaudeQuotaCache;
use crate::process::{find_binary, probe_cli_version};
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["claude"];

/// Claude Code 厂商驱动。
#[derive(Default)]
pub struct ClaudeDriver {
    quota_cache: Arc<ClaudeQuotaCache>,
}

impl ClaudeDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionDriver for ClaudeDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    async fn probe(&self) -> ProviderInfo {
        probe_claude_cli().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_claude_quota(&self.quota_cache).await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = find_claude_bin()?;
        let (handle, rx) = session::ClaudeSession::open(bin, spec, Arc::clone(&self.quota_cache))?;
        Ok((Box::new(handle), rx))
    }
}

fn find_claude_bin() -> Result<PathBuf, ProviderError> {
    find_binary(Some("MESHAGENT_CLAUDE_BIN"), CANDIDATES)
        .ok_or_else(|| ProviderError::Unavailable("未找到 Claude Code CLI (`claude`)".into()))
}

async fn probe_claude_cli() -> ProviderInfo {
    let Ok(bin) = find_claude_bin() else {
        return ProviderInfo {
            kind: ProviderKind::Claude,
            label: "Claude Code".into(),
            protocol: "Stream".into(),
            available: false,
            version: None,
            default_model: None,
            models: Vec::new(),
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Claude),
        };
    };
    let version = probe_cli_version(&bin, PROBE_TIMEOUT).await;
    let efforts = vec![
        "low".into(),
        "medium".into(),
        "high".into(),
        "xhigh".into(),
        "max".into(),
    ];
    let models = vec![
        ModelInfo {
            id: "sonnet".into(),
            label: "Claude Sonnet".into(),
            efforts: efforts.clone(),
            default_effort: Some("high".into()),
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
        },
        ModelInfo {
            id: "opus".into(),
            label: "Claude Opus".into(),
            efforts: efforts.clone(),
            default_effort: Some("high".into()),
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
        },
        ModelInfo {
            id: "fable".into(),
            label: "Claude Fable".into(),
            efforts,
            default_effort: Some("high".into()),
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
        },
        ModelInfo {
            id: "haiku".into(),
            label: "Claude Haiku".into(),
            efforts: Vec::new(),
            default_effort: None,
            supports_fast: false,
            supports_thinking: false,
            default_thinking: false,
            supports_image: true,
        },
    ];
    ProviderInfo {
        kind: ProviderKind::Claude,
        label: "Claude Code".into(),
        protocol: "Stream".into(),
        available: true,
        version,
        default_model: Some("sonnet".into()),
        models,
        auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Claude),
    }
}
