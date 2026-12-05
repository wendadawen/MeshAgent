//! OpenAI Codex CLI 驱动适配：基于常驻 `codex app-server --stdio` 双向 JSON-RPC。

mod conn;
mod map;
mod session;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mesh_protocol::{ModelInfo, ProviderInfo, ProviderKind, SlashCommand};
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

use crate::process::{find_binary, first_non_empty_line, run_short, shell_quote};
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession, ProviderError, SessionDriver, SessionLaunchSpec};

const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CANDIDATES: &[&str] = &["codex"];

struct CachedProbe {
    at: Instant,
    info: ProviderInfo,
}

/// Codex 厂商驱动。
pub struct CodexDriver {
    probe_cache: Mutex<Option<CachedProbe>>,
}

impl CodexDriver {
    pub fn new() -> Self {
        Self {
            probe_cache: Mutex::new(None),
        }
    }
}

impl Default for CodexDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SessionDriver for CodexDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Codex
    }

    async fn probe(&self) -> ProviderInfo {
        if let Some(cached) = self.probe_cache.lock().await.as_ref()
            && cached.at.elapsed() < PROBE_CACHE_TTL
        {
            return cached.info.clone();
        }
        let info = probe_codex_cli().await;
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
        let bin = find_codex_bin()?;
        let (handle, rx) = session::CodexSession::open(bin, spec)?;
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

    fn resume_command(&self, external_id: &str, cwd: &str) -> Option<String> {
        Some(format!(
            "cd {} && codex resume {}",
            shell_quote(cwd),
            shell_quote(external_id)
        ))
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
    let models = probe_codex_models(&bin).await;
    let default_model = models.first().map(|m| m.id.clone());
    ProviderInfo {
        kind: ProviderKind::Codex,
        label: "Codex CLI".into(),
        available: true,
        version,
        default_model,
        models,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_command_quotes_shell_args() {
        let driver = CodexDriver::new();
        assert_eq!(
            driver.resume_command("thr-1", "/tmp/a'b").as_deref(),
            Some(r"cd '/tmp/a'\''b' && codex resume 'thr-1'")
        );
    }
}
