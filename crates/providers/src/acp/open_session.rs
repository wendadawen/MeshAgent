//! ACP 会话新建/恢复协商（`session/resume` -> `session/load` -> `session/new`）与传统模型回退拼装。

#[cfg(test)]
use std::path::PathBuf;
use std::time::Duration;

use mesh_protocol::ExternalMcpServer;
use serde_json::{Value, json};
use tracing::warn;

#[cfg(test)]
use crate::acp::AcpAdapter;
use crate::acp::map::{AcpSystemPromptMode, attach_session_system_prompt, merge_session_meta};
#[cfg(test)]
use crate::acp::models::AcpModel;
use crate::redact::redact_mcp_secrets;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcFailure};
use crate::traits::ProviderError;

const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MISMATCHED_SESSION_ID_ERR: &str = "ACP 续聊返回了不同的会话编号，已拒绝继续";

pub(super) fn legacy_fallback_model(
    requested: &str,
    effort: Option<&str>,
    parameterized: bool,
) -> (String, Option<String>) {
    if parameterized {
        return (requested.to_owned(), effort.map(str::to_owned));
    }
    let Some(eff) = effort.map(str::trim).filter(|e| !e.is_empty()) else {
        return (requested.to_owned(), None);
    };
    let (base, _) = crate::acp::models::split_effort(requested);
    (format!("{base}-{eff}"), Some(eff.to_owned()))
}

fn attach_session_context(
    params: &mut Value,
    prompt_mode: Option<AcpSystemPromptMode>,
    system_prompt: Option<&str>,
    extra_meta: Option<&Value>,
) {
    attach_session_system_prompt(params, prompt_mode, system_prompt);
    if let Some(meta) = extra_meta {
        merge_session_meta(params, meta);
    }
}

pub(super) struct OpenSessionReq<'a> {
    pub saved_id: Option<String>,
    pub cwd: &'a str,
    pub mcp_json: &'a Value,
    pub mcp_servers: &'a [ExternalMcpServer],
    pub prompt_mode: Option<AcpSystemPromptMode>,
    pub system_prompt: Option<&'a str>,
    pub can_resume: bool,
    pub extra_meta: Option<&'a Value>,
}

async fn try_existing_session(
    rpc: &JsonRpcClient,
    method: &str,
    existing_id: &str,
    req: &OpenSessionReq<'_>,
) -> Result<Result<Value, String>, ProviderError> {
    let mut params = json!({
        "sessionId": existing_id,
        "cwd": req.cwd,
        "mcpServers": req.mcp_json,
    });
    attach_session_context(
        &mut params,
        req.prompt_mode,
        req.system_prompt,
        req.extra_meta,
    );
    match rpc
        .call_detailed(method, params, Some(SESSION_TIMEOUT))
        .await
    {
        Ok(res) => {
            if let Some(actual) = res.get("sessionId").filter(|v| !v.is_null())
                && actual.as_str() != Some(existing_id)
            {
                return Err(ProviderError::Process(MISMATCHED_SESSION_ID_ERR.into()));
            }
            Ok(Ok(res))
        }
        Err(RpcFailure::Remote(ProviderError::Unsupported(detail))) if method == "session/load" => {
            Err(ProviderError::Unsupported(redact_mcp_secrets(
                &detail,
                req.mcp_servers,
            )))
        }
        Err(RpcFailure::Remote(err)) if !rpc.is_closed() => {
            Ok(Err(redact_mcp_secrets(&err.to_string(), req.mcp_servers)))
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) async fn open_or_load_session(
    rpc: &JsonRpcClient,
    req: OpenSessionReq<'_>,
) -> Result<(String, Value, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = req.saved_id.as_deref() {
        if req.can_resume {
            match try_existing_session(rpc, "session/resume", existing_id, &req).await? {
                Ok(res) => return Ok((existing_id.to_owned(), res, None)),
                Err(redacted) => {
                    if crate::json_util::is_transient_or_auth_error(&redacted.to_ascii_lowercase())
                    {
                        return Err(ProviderError::Process(redacted));
                    }
                    warn!("ACP session/resume 失败，降级尝试 session/load: {redacted}");
                }
            }
        }
        match try_existing_session(rpc, "session/load", existing_id, &req).await? {
            Ok(res) => return Ok((existing_id.to_owned(), res, None)),
            Err(redacted) => {
                // 仅明确属于会话缺失或历史损坏时才回退新建；429/401/403/5xx 等错误直接上抛保留 external_id。
                let lower = redacted.to_ascii_lowercase();
                if !crate::json_util::is_missing_or_corrupt_session_error(&lower, Some(existing_id))
                {
                    return Err(ProviderError::Process(redacted));
                }
                warn!("ACP session/load 会话缺失或已损坏，回退新建会话: {redacted}");
                reset_reason = Some(format!("ACP 续聊失败已重建会话: {redacted}"));
            }
        }
    }
    let mut params = json!({ "cwd": req.cwd, "mcpServers": req.mcp_json });
    attach_session_context(
        &mut params,
        req.prompt_mode,
        req.system_prompt,
        req.extra_meta,
    );
    let res = rpc
        .call("session/new", params, Some(SESSION_TIMEOUT))
        .await?;
    let sid = res
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| ProviderError::Process("ACP session/new 未返回 sessionId".into()))?
        .to_string();
    Ok((sid, res, reset_reason))
}

#[cfg(test)]
pub(super) struct StubAdapter;

#[cfg(test)]
#[async_trait::async_trait]
impl AcpAdapter for StubAdapter {
    fn kind(&self) -> mesh_protocol::ProviderKind {
        mesh_protocol::ProviderKind::Agy
    }

    async fn probe(&self) -> (mesh_protocol::ProviderInfo, Vec<AcpModel>) {
        (
            crate::session_kit::unavailable_provider_info(
                mesh_protocol::ProviderKind::Agy,
                "Stub",
                "ACP",
            ),
            Vec::new(),
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Err(ProviderError::Unavailable("test stub".into()))
    }
}
