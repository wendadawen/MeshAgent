//! OpenAI Codex CLI 驱动适配：基于常驻 `codex app-server --stdio` 双向 JSON-RPC。

mod conn;
mod map;
mod quota;
mod routing;
mod session;
mod tools;
mod usage;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use serde_json::json;
use tokio::sync::mpsc;

use crate::process::{find_binary, probe_cli_version};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{
    DriverEvent, DriverSession, ProviderError, ProviderQuotaSnapshot, SessionDriver,
    SessionLaunchSpec,
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["codex"];

/// Codex 厂商驱动。
#[derive(Default)]
pub struct CodexDriver;

impl CodexDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl SessionDriver for CodexDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    async fn probe(&self) -> ProviderInfo {
        probe_codex_cli().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_codex_quota().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let bin = find_codex_bin()?;
        let (handle, rx) = session::CodexSession::open(bin, spec)?;
        Ok((Box::new(handle), rx))
    }
}

fn find_codex_bin() -> Result<PathBuf, ProviderError> {
    find_binary(Some("MESHAGENT_CODEX_BIN"), CANDIDATES)
        .ok_or_else(|| ProviderError::Unavailable("未找到 Codex CLI (`codex`)".into()))
}

async fn probe_codex_cli() -> ProviderInfo {
    let Ok(bin) = find_codex_bin() else {
        return ProviderInfo {
            kind: ProviderKind::Codex,
            label: "Codex CLI".into(),
            protocol: "JSON-RPC".into(),
            available: false,
            version: None,
            default_model: None,
            models: Vec::new(),
            native_steer: false,
            native_compact: false,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Codex),
        };
    };
    let (version, models) = tokio::join!(
        probe_cli_version(&bin, PROBE_TIMEOUT),
        probe_codex_models(&bin),
    );
    let default_model = models.first().map(|m| m.id.clone());
    ProviderInfo {
        kind: ProviderKind::Codex,
        label: "Codex CLI".into(),
        protocol: "JSON-RPC".into(),
        available: true,
        version,
        default_model,
        models,
        native_steer: true,
        native_compact: true,
        auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Codex),
    }
}

async fn probe_codex_models(bin: &Path) -> Vec<ModelInfo> {
    let cwd = std::env::temp_dir();
    let args = vec!["app-server".to_string(), "--stdio".to_string()];
    let Ok((ch, rx)) = NdjsonChannel::spawn(bin, &args, &cwd, &[]) else {
        return Vec::new();
    };
    let (rpc, inbound) = JsonRpcClient::new(ch, rx);
    drop(inbound);
    let init = rpc
        .call(
            "initialize",
            json!({
                "clientInfo": { "name": "meshagent", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": {}
            }),
            Some(PROBE_TIMEOUT),
        )
        .await;
    let models = if init.is_ok() {
        let _ = rpc.notify("initialized", json!({})).await;
        match rpc.call("model/list", json!({}), Some(PROBE_TIMEOUT)).await {
            Ok(res) => map::parse_model_list(&res),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    rpc.shutdown().await;
    models
}
