//! Cursor CLI 驱动适配：复用标准 ACP 常驻会话引擎（`agent acp`）。

mod models;
mod quota;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{ErrorCode, ModelInfo, ProviderInfo, ProviderKind};
use serde_json::json;

use crate::acp::models::{
    AcpModel, default_resolve_model, extract_context_tier, model_stem, parse_available_models,
};
use crate::acp::{AcpAdapter, define_acp_driver};
use crate::process::{find_binary, probe_cli_version, run_short, utf8_path};
use crate::session_kit::unavailable_provider_info;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{ProviderError, ProviderQuotaSnapshot};

const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const CANDIDATES: &[&str] = &["agent", "cursor-agent"];

define_acp_driver!(
    "Cursor 厂商驱动（内部委托给标准 ACP 常驻引擎）。",
    CursorDriver,
    CursorAdapter
);

struct CursorAdapter;

pub(super) fn find_cursor_bin() -> Option<PathBuf> {
    find_binary(Some("MESHAGENT_CURSOR_BIN"), CANDIDATES)
}

#[async_trait]
impl AcpAdapter for CursorAdapter {
    fn parameterized_picker(&self) -> bool {
        true
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Cursor
    }

    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
        probe_cursor_cli().await
    }

    async fn probe_quota(&self) -> ProviderQuotaSnapshot {
        quota::probe_cursor_quota().await
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        let bin = find_cursor_bin()
            .ok_or_else(|| ProviderError::Unavailable("未找到 Cursor CLI (`agent`)".into()))?;
        // 不覆盖用户或组织为 Cursor 配置的沙箱策略。
        Ok((bin, vec!["acp".into()]))
    }

    fn terminal_error(&self, chunk: &str) -> Option<ErrorCode> {
        // Cursor ACP 的异常处理会独立发送两个换行开头的错误帧，随后照常返回 end_turn。
        // 只接受完整的单行异常帧，不在普通正文或工具输出中搜索错误关键词。
        if let Some(reason) = chunk.strip_prefix("\n\nError: RetriableError: ") {
            if reason.is_empty() || reason.contains(['\n', '\r']) {
                return None;
            }
            return Some(if reason.starts_with("Connection ") {
                ErrorCode::AgentConnection
            } else {
                ErrorCode::TurnFailed
            });
        }
        if let Some(reason) = chunk.strip_prefix("\n\nError: [unauthenticated] ")
            && !reason.is_empty()
            && !reason.contains(['\n', '\r'])
        {
            return Some(ErrorCode::TurnFailed);
        }
        None
    }
}

async fn probe_cursor_cli() -> (ProviderInfo, Vec<AcpModel>) {
    let Some(bin) = find_cursor_bin() else {
        return (
            unavailable_provider_info(ProviderKind::Cursor, "Cursor CLI", "ACP"),
            Vec::new(),
        );
    };
    let (version, cli_out, acp_models) = tokio::join!(
        probe_cli_version(&bin, PROBE_CMD_TIMEOUT),
        run_short(&bin, &["models"], PROBE_CMD_TIMEOUT),
        probe_cursor_acp_models(&bin),
    );
    let (cli_models, cli_raw) = match cli_out {
        Ok(out) if out.success => models::parse_models_output(&out.stdout),
        _ => (Vec::new(), Vec::new()),
    };
    let (found_models, raw_models) = if acp_models.is_empty() {
        (cli_models, cli_raw)
    } else {
        (reconcile_acp_models(cli_models, &acp_models), acp_models)
    };
    (
        ProviderInfo {
            kind: ProviderKind::Cursor,
            label: "Cursor CLI".into(),
            protocol: "ACP".into(),
            available: true,
            version,
            default_model: models::pick_default_model(&found_models),
            models: found_models,
            native_steer: false,
            native_compact: false,
            auto_compact: crate::auto_compact::auto_compact_spec(ProviderKind::Cursor),
        },
        raw_models,
    )
}

/// 探测 `agent acp` 真实暴露的 `availableModels`（避免把仅支持交互 CLI 的模型暴露给 ACP 会话导致切模型必败）。
/// 注：探测阶段一次 `session/new` 需同步读取所有模型的默认 `context=` 档位，正式会话仍全程走原生 `parameterizedModelPicker`。
async fn probe_cursor_acp_models(bin: &Path) -> Vec<AcpModel> {
    let cwd = std::env::temp_dir();
    let Ok(cwd_text) = utf8_path(&cwd) else {
        return Vec::new();
    };
    let args = ["acp".to_owned()];
    let Ok((channel, inbound)) = NdjsonChannel::spawn(bin, &args, &cwd, &[]) else {
        return Vec::new();
    };
    let (rpc, rx) = JsonRpcClient::new(channel, inbound);
    drop(rx);
    let result = tokio::time::timeout(ACP_PROBE_TIMEOUT, async {
        rpc.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {}
            }),
            Some(ACP_PROBE_TIMEOUT),
        )
        .await
        .ok()?;
        let session = rpc
            .call(
                "session/new",
                json!({
                    "cwd": cwd_text,
                    "mcpServers": []
                }),
                Some(ACP_PROBE_TIMEOUT),
            )
            .await
            .ok()?;
        Some(parse_available_models(&session))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    rpc.shutdown().await;
    result
}

fn matches_cursor_stem(model_id_lower: &str, stem: &str) -> bool {
    model_id_lower == stem
        || model_id_lower.strip_prefix("cursor-") == Some(stem)
        || (model_id_lower == "auto" && stem.starts_with("auto"))
}

/// 以 `agent acp` 真实暴露的模型列表为权威边界过滤 `agent models`，补齐仅在 ACP 出现的新模型，并聚合各模型的 `context=` 上下文窗口档位。
fn reconcile_acp_models(cli_models: Vec<ModelInfo>, acp_models: &[AcpModel]) -> Vec<ModelInfo> {
    let mut kept: Vec<ModelInfo> = cli_models
        .into_iter()
        .filter(|m| {
            default_resolve_model(
                &m.id,
                m.default_effort.as_deref(),
                false,
                m.default_thinking,
                None,
                acp_models,
            )
            .is_some()
        })
        .collect();
    for raw in acp_models {
        let stem = model_stem(&raw.id);
        if stem.is_empty() {
            continue;
        }
        let already = kept
            .iter()
            .any(|m| matches_cursor_stem(&m.id.to_ascii_lowercase(), &stem));
        if !already {
            kept.push(ModelInfo {
                id: stem,
                label: raw.name.clone(),
                efforts: Vec::new(),
                default_effort: None,
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            });
        }
    }
    for model in &mut kept {
        let id_low = model.id.to_ascii_lowercase();
        let mut tiers: Vec<String> = Vec::new();
        for raw in acp_models {
            let stem = model_stem(&raw.id);
            if matches_cursor_stem(&id_low, &stem)
                && let Some(tier) = extract_context_tier(&raw.id)
                && !tiers.iter().any(|t| t == &tier)
            {
                tiers.push(tier);
            }
        }
        if !tiers.is_empty() {
            model.default_context_tier = tiers.first().cloned();
            model.context_tiers = tiers;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_acp_models_strips_unsupported_cli_models_and_keeps_aliases() {
        let (cli, _) = models::parse_models_output(
            "auto - Auto (default)\n\
             claude-opus-5-5-high - Claude Opus 5.5 1M High\n\
             grok-4.7-high - Grok 4.7 High\n\
             cursor-grok-4.6-high - Grok 4.6\n",
        );
        let acp = vec![
            AcpModel {
                id: "auto-smart[optimize_for=balanced]".into(),
                name: "Auto Balance".into(),
            },
            AcpModel {
                id: "grok-4.7[context=256k,reasoning_effort=high,fast=true]".into(),
                name: "grok-4.7".into(),
            },
            AcpModel {
                id: "grok-4.6[effort=high,fast=true]".into(),
                name: "grok-4.6".into(),
            },
            AcpModel {
                id: "glm-5p3[reasoning=high]".into(),
                name: "glm-5p3".into(),
            },
        ];
        let out = reconcile_acp_models(cli, &acp);
        let ids: Vec<&str> = out.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"grok-4.7"));
        assert!(ids.contains(&"cursor-grok-4.6"));
        assert!(ids.contains(&"auto"));
        assert!(ids.contains(&"glm-5p3"));
        assert!(!ids.contains(&"claude-opus-5-5"));
        let grok = out.iter().find(|m| m.id == "grok-4.7");
        assert_eq!(
            grok.map(|m| m.context_tiers.as_slice()),
            Some(&["256k".to_string()][..])
        );
        assert_eq!(
            grok.and_then(|m| m.default_context_tier.as_deref()),
            Some("256k")
        );
    }

    #[test]
    fn terminal_error_classifies_cursor_retriable_and_unauthenticated_frames() {
        let adapter = CursorAdapter;
        assert_eq!(
            adapter.terminal_error("\n\nError: RetriableError: Connection stalled"),
            Some(ErrorCode::AgentConnection)
        );
        assert_eq!(
            adapter.terminal_error("\n\nError: RetriableError: upstream 500"),
            Some(ErrorCode::TurnFailed)
        );
        assert_eq!(
            adapter.terminal_error("\n\nError: [unauthenticated] token expired"),
            Some(ErrorCode::TurnFailed)
        );
        assert_eq!(adapter.terminal_error("Error: normal text"), None);
    }
}
