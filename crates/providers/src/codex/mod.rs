//! OpenAI Codex CLI 驱动适配：基于常驻 `codex app-server --stdio` 双向 JSON-RPC。

mod conn;
mod map;
mod quota;
mod session;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind};
use serde_json::json;
use tokio::sync::mpsc;

use crate::process::{find_binary, first_non_empty_line, run_short};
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
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Codex),
        };
    };
    let version = match run_short(&bin, &["--version"], None, &[], PROBE_TIMEOUT).await {
        Ok(out) if out.success => first_non_empty_line(&out.stdout, 120)
            .or_else(|| first_non_empty_line(&out.stderr, 120)),
        _ => None,
    };
    let models = probe_codex_models(&bin).await;
    let default_model = models.first().map(|m| m.id.clone());
    ProviderInfo {
        kind: ProviderKind::Codex,
        label: "Codex CLI".into(),
        protocol: "JSON-RPC".into(),
        available: true,
        version,
        default_model,
        models,
        auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Codex),
    }
}

async fn probe_codex_models(bin: &Path) -> Vec<ModelInfo> {
    let cwd = std::env::temp_dir();
    let args = vec!["app-server".to_string(), "--stdio".to_string()];
    let Ok((ch, rx)) = NdjsonChannel::spawn(bin, &args, &cwd, &[]) else {
        return Vec::new();
    };
    let (rpc, _inbound) = JsonRpcClient::new(ch, rx);
    let init = rpc
        .call(
            "initialize",
            json!({
                "clientInfo": { "name": "meshagent", "version": "0.1.0" },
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
