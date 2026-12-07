//! Cursor CLI 驱动适配：复用标准 ACP 常驻会话引擎（`agent acp`）。

mod models;
mod quota;

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ProviderInfo, ProviderKind};
use tokio::sync::{Mutex, mpsc};

use crate::acp::{AcpAdapter, AcpDriver, AcpModel};
use crate::process::{find_binary, first_non_empty_line, run_short, strip_noise};
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["agent", "cursor-agent"];

/// Cursor 厂商驱动（内部委托给标准 ACP 常驻引擎）。
pub struct CursorDriver(AcpDriver<CursorAdapter>);

struct CursorAdapter {
    raw_models: Mutex<Vec<AcpModel>>,
}

impl CursorDriver {
    pub fn new() -> Self {
        Self(AcpDriver::from_adapter(CursorAdapter {
            raw_models: Mutex::new(Vec::new()),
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

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_cursor_quota().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.0.open(spec).await
    }
}

#[async_trait]
impl AcpAdapter for CursorAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    async fn probe(&self) -> ProviderInfo {
        let (info, raw) = probe_cursor_cli().await;
        if !raw.is_empty() {
            *self.raw_models.lock().await = raw;
        }
        info
    }

    async fn cached_models(&self) -> Vec<AcpModel> {
        self.raw_models.lock().await.clone()
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES)
            .ok_or_else(|| ProviderError::Unavailable("未找到 Cursor CLI (`agent`)".into()))?;
        // 显式关闭沙箱，避免用户本机配置开启后与其余三家行为不一致。
        let args = ["--sandbox", "disabled", "acp"];
        Ok((bin, args.iter().map(|s| (*s).to_string()).collect()))
    }
}

async fn probe_cursor_cli() -> (ProviderInfo, Vec<AcpModel>) {
    let Some(bin) = find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES) else {
        return (
            ProviderInfo {
                kind: ProviderKind::Cursor,
                label: "Cursor CLI".into(),
                protocol: "ACP".into(),
                available: false,
                version: None,
                default_model: None,
                models: Vec::new(),
                auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Cursor),
            },
            Vec::new(),
        );
    };
    let version = match run_short(&bin, &["--version"], None, &[], PROBE_CMD_TIMEOUT).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    };
    let (found_models, raw_models) =
        match run_short(&bin, &["models"], None, &[], PROBE_CMD_TIMEOUT).await {
            Ok(out) if out.success => (
                models::parse_models_output(&out.stdout),
                parse_raw_cursor_models(&out.stdout),
            ),
            _ => (Vec::new(), Vec::new()),
        };
    (
        ProviderInfo {
            kind: ProviderKind::Cursor,
            label: "Cursor CLI".into(),
            protocol: "ACP".into(),
            available: true,
            version,
            default_model: models::pick_default_model(&found_models)
                .or_else(|| Some("grok-4.7".into())),
            models: found_models,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Cursor),
        },
        raw_models,
    )
}

fn parse_raw_cursor_models(raw: &str) -> Vec<AcpModel> {
    strip_noise(raw)
        .lines()
        .filter_map(|line| {
            let (id, name) = line.split_once(" - ")?;
            let id = id.trim();
            if id.is_empty() || id.chars().any(char::is_whitespace) {
                return None;
            }
            Some(AcpModel {
                id: id.to_owned(),
                name: name.trim().to_owned(),
            })
        })
        .collect()
}
