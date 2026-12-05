//! Claude Code CLI 驱动适配：基于常驻双向 `stream-json` 与 SDK 控制协议。

mod conn;
mod control;
mod map;
mod session;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind, SlashCommand};
use tokio::sync::{Mutex, mpsc};

use crate::process::{find_binary, first_non_empty_line, run_short};
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["claude"];

struct CachedProbe {
    at: Instant,
    info: ProviderInfo,
}

/// Claude Code 厂商驱动。
pub struct ClaudeDriver {
    probe_cache: Mutex<Option<CachedProbe>>,
}

impl ClaudeDriver {
    pub fn new() -> Self {
        Self {
            probe_cache: Mutex::new(None),
        }
    }
}

impl Default for ClaudeDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SessionDriver for ClaudeDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    async fn probe(&self) -> ProviderInfo {
        if let Some(cached) = self.probe_cache.lock().await.as_ref()
            && cached.at.elapsed() < PROBE_CACHE_TTL
        {
            return cached.info.clone();
        }
        let info = probe_claude_cli().await;
        if info.available {
            *self.probe_cache.lock().await = Some(CachedProbe {
                at: Instant::now(),
                info: info.clone(),
            });
        }
        info
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = find_claude_bin()?;
        let (handle, rx) = session::ClaudeSession::open(bin, spec)?;
        Ok((Box::new(handle), rx))
    }

    fn slash_commands(&self) -> Vec<SlashCommand> {
        vec![
            SlashCommand {
                name: "/compact".into(),
                description: "压缩当前会话上下文".into(),
            },
            SlashCommand {
                name: "/clear".into(),
                description: "清空当前对话上下文".into(),
            },
            SlashCommand {
                name: "/model".into(),
                description: "查看或切换模型".into(),
            },
            SlashCommand {
                name: "/help".into(),
                description: "显示可用斜杠命令".into(),
            },
        ]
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
            available: false,
            version: None,
            default_model: None,
            models: Vec::new(),
        };
    };
    let version = match run_short(&bin, &["--version"], None, &[], PROBE_TIMEOUT).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    };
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
            context_limit: Some(200_000),
            efforts: efforts.clone(),
            default_effort: Some("high".into()),
            supports_fast: false,
            supports_image: true,
        },
        ModelInfo {
            id: "opus".into(),
            label: "Claude Opus".into(),
            context_limit: Some(200_000),
            efforts,
            default_effort: Some("high".into()),
            supports_fast: false,
            supports_image: true,
        },
        ModelInfo {
            id: "haiku".into(),
            label: "Claude Haiku".into(),
            context_limit: Some(200_000),
            efforts: Vec::new(),
            default_effort: None,
            supports_fast: false,
            supports_image: true,
        },
    ];
    ProviderInfo {
        kind: ProviderKind::Claude,
        label: "Claude Code".into(),
        available: true,
        version,
        default_model: Some("sonnet".into()),
        models,
    }
}
