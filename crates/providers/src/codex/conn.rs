//! Codex 常驻连接管理：握手、thread 新建/恢复与服务端通知/反向审批/提问分派。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use uuid::Uuid;

use crate::codex::map::{
    ApprovalStyle, SANDBOX_MODE, approval_cancel_reply, approval_policy, approval_reply,
    map_agent_message_completed, map_notification, parse_approval_request, parse_turn_completed,
    parse_user_question,
};
use crate::codex::usage::CodexUsageTracker;
use crate::process::{redact_mcp_secrets, utf8_path};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const THREAD_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub style: ApprovalStyle,
}

pub(super) struct PendingQuestion {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
    pub question_keys: Vec<String>,
}

pub(super) struct LiveCodex {
    pub rpc: Arc<JsonRpcClient>,
    pub thread_id: String,
}

pub(super) struct CodexState {
    pub bin: PathBuf,
    pub scope: mesh_execution::SessionScope,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub auto_compact_tokens: Option<u64>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model: Mutex<String>,
    pub effort: Mutex<Option<String>>,
    pub permission: Mutex<PermissionMode>,
    pub conn: Mutex<Option<Arc<LiveCodex>>>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越 20-50 秒启动，确保 `stop()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: Mutex<HashMap<String, PendingApproval>>,
    pub questions: Mutex<HashMap<String, PendingQuestion>>,
    pub active_turn_id: Mutex<Option<String>>,
    pub start_gate: Mutex<()>,
    pub usage_tracker: Mutex<CodexUsageTracker>,
    pub turn_active: AtomicBool,
    /// 是否正在执行显式手动压缩（`/compact`），防止正常轮次中的自动压缩 `thread/compacted` 误截断对话。
    pub compacting: AtomicBool,
    pub cancelled: AtomicBool,
    pub stopped: AtomicBool,
}

impl CodexState {
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveCodex>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("会话已停止".into()));
        }
        if let Some(existing) = self.conn.lock().await.as_ref()
            && !existing.rpc.is_closed()
        {
            return Ok(Arc::clone(existing));
        }

        let (args, extra_env) = build_codex_launch(&self.mcp_servers, self.auto_compact_tokens);
        let cwd_text = utf8_path(&self.cwd)?;
        let cmd = self.scope.agent(
            &self.bin,
            &self.cwd,
            mesh_protocol::ProviderKind::Codex,
            self.external_id.lock().await.as_deref(),
        );
        let (channel, raw_rx) = NdjsonChannel::session(cmd, &args, &self.cwd, &extra_env)?;
        let (rpc, inbound_rx) = JsonRpcClient::new(channel, raw_rx);
        let rpc = Arc::new(rpc);

        let state_loop = Arc::clone(self);
        let rpc_loop = Arc::clone(&rpc);
        tokio::spawn(async move {
            pump_inbound(state_loop, rpc_loop, inbound_rx).await;
        });

        let init_res = rpc
            .call(
                "initialize",
                json!({
                    "clientInfo": { "name": "meshagent", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": {}
                }),
                Some(INIT_TIMEOUT),
            )
            .await;
        if let Err(err) = init_res {
            rpc.shutdown().await;
            return Err(err);
        }
        let _ = rpc.notify("initialized", json!({})).await;

        let model = self.model.lock().await.clone();
        let policy = approval_policy(*self.permission.lock().await);
        let saved_id = self.external_id.lock().await.clone();
        let (thread_id, reset_reason) =
            match open_or_resume_thread(&rpc, saved_id, &cwd_text, &model, policy).await {
                Ok(pair) => pair,
                Err(err) => {
                    rpc.shutdown().await;
                    return Err(err);
                }
            };

        let live = Arc::new(LiveCodex {
            rpc: Arc::clone(&rpc),
            thread_id: thread_id.clone(),
        });
        {
            let mut guard = self.conn.lock().await;
            if self.stopped.load(Ordering::SeqCst) {
                drop(guard);
                rpc.shutdown().await;
                return Err(ProviderError::Process("会话已停止".into()));
            }
            *guard = Some(Arc::clone(&live));
        }
        self.usage_tracker.lock().await.reset_thread();

        if let Some(reason) = reset_reason {
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        let mut ext = self.external_id.lock().await;
        let changed = ext.as_deref() != Some(thread_id.as_str());
        *ext = Some(thread_id.clone());
        drop(ext);
        if changed {
            let _ = self.events.send(DriverEvent::ExternalId {
                external_id: thread_id,
            });
        }

        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(live)
    }

    pub(super) async fn finish_turn(
        &self,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
    ) {
        if !self.turn_active.swap(false, Ordering::SeqCst) {
            return;
        }
        self.compacting.store(false, Ordering::SeqCst);
        *self.active_turn_id.lock().await = None;
        let usage = self.usage_tracker.lock().await.finish_turn();
        self.cancel_pending_requests().await;
        let _ = self.events.send(DriverEvent::TurnFinished {
            ok,
            interrupted,
            error,
            usage,
        });
    }

    pub(super) async fn cancel_pending_requests(&self) {
        let items: Vec<PendingApproval> = {
            let mut map = self.approvals.lock().await;
            map.drain().map(|(_, item)| item).collect()
        };
        for item in items {
            let _ = item
                .rpc
                .reply_ok(item.rpc_id, approval_cancel_reply(item.style))
                .await;
        }
        let qs: Vec<PendingQuestion> = {
            let mut map = self.questions.lock().await;
            map.drain().map(|(_, item)| item).collect()
        };
        for q in qs {
            let _ = q.rpc.reply_ok(q.rpc_id, json!({ "answers": {} })).await;
        }
    }
}

/// 为 `codex app-server --stdio` 构造启动参数与私有环境变量：
/// - 校验合法裸键避免不同服务名碰撞覆写；
/// - 始终显式下发 `args` 与 `enabled=true`，防止被本机 `~/.codex/config.toml` 字段残留污染；
/// - 优先经 `env_vars` + 子进程私有环境传递无冲突密钥，避免经 CLI `argv` 明文暴露给 `ps`。
fn build_codex_launch(
    mcp_servers: &[ExternalMcpServer],
    auto_compact_tokens: Option<u64>,
) -> (Vec<String>, Vec<(String, String)>) {
    let mut args = vec!["app-server".to_string(), "--stdio".to_string()];
    if let Some(limit) = auto_compact_tokens {
        args.push("-c".to_string());
        args.push(format!("model_auto_compact_token_limit={limit}"));
    }
    let mut env_owners: HashMap<&str, Option<&str>> = HashMap::new();
    for server in mcp_servers {
        for (k, v) in &server.env {
            let key = k.trim();
            if !is_valid_env_key(key) {
                continue;
            }
            env_owners
                .entry(key)
                .and_modify(|existing| {
                    if *existing != Some(v.as_str()) {
                        *existing = None;
                    }
                })
                .or_insert(Some(v.as_str()));
        }
    }
    let mut extra_env: Vec<(String, String)> = Vec::new();
    let mut extra_env_added: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_servers: std::collections::HashSet<String> = std::collections::HashSet::new();
    for server in mcp_servers {
        let key = server.name.trim();
        let command = server.command.trim();
        if !is_valid_codex_server_key(key)
            || command.is_empty()
            || !seen_servers.insert(key.to_ascii_lowercase())
        {
            continue;
        }
        let prefix = format!("mcp_servers.{key}");
        if let Ok(cmd_val) = serde_json::to_string(command) {
            args.push("-c".to_string());
            args.push(format!("{prefix}.command={cmd_val}"));
        }
        if let Ok(args_val) = serde_json::to_string(&server.args) {
            args.push("-c".to_string());
            args.push(format!("{prefix}.args={args_val}"));
        }
        args.push("-c".to_string());
        args.push(format!("{prefix}.enabled=true"));

        let mut forwarded_vars: Vec<String> = Vec::new();
        for (k, v) in &server.env {
            let env_key = k.trim();
            if !is_valid_env_key(env_key) {
                continue;
            }
            if env_owners.get(env_key).copied().flatten().is_some() {
                forwarded_vars.push(env_key.to_string());
                if extra_env_added.insert(env_key.to_string()) {
                    extra_env.push((env_key.to_string(), v.clone()));
                }
            } else if let Ok(qv) = serde_json::to_string(v) {
                args.push("-c".to_string());
                args.push(format!("{prefix}.env.{env_key}={qv}"));
            }
        }
        if !forwarded_vars.is_empty()
            && let Ok(vars_val) = serde_json::to_string(&forwarded_vars)
        {
            args.push("-c".to_string());
            args.push(format!("{prefix}.env_vars={vars_val}"));
        }
    }
    (args, extra_env)
}

fn is_valid_codex_server_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

async fn open_or_resume_thread(
    rpc: &JsonRpcClient,
    saved_id: Option<String>,
    cwd: &str,
    model: &str,
    policy: &str,
) -> Result<(String, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = saved_id {
        let mut params = json!({
            "threadId": existing_id,
            // 只核对原生线程，不回传 Hub 已保存的历史，避免长会话撑破单帧上限。
            "excludeTurns": true,
            "cwd": cwd,
            "approvalPolicy": policy,
            "sandbox": SANDBOX_MODE,
        });
        if !model.trim().is_empty() && model != "default" {
            params["model"] = Value::String(model.to_string());
        }
        match rpc
            .call("thread/resume", params, Some(THREAD_TIMEOUT))
            .await
        {
            Ok(result) => {
                if result.pointer("/thread/id").and_then(Value::as_str) != Some(&existing_id) {
                    return Err(ProviderError::Process(
                        "恢复的 Codex 线程与当前会话不符".into(),
                    ));
                }
                return Ok((existing_id, None));
            }
            Err(err) if rpc.is_closed() => return Err(err),
            Err(err) => {
                warn!("Codex thread/resume 失败，回退新建会话: {err}");
                reset_reason = Some(format!("Codex 续聊失败已重建会话: {err}"));
            }
        }
    }
    let mut params = json!({ "cwd": cwd, "approvalPolicy": policy, "sandbox": SANDBOX_MODE });
    if !model.trim().is_empty() && model != "default" {
        params["model"] = Value::String(model.to_string());
    }
    let res = rpc
        .call("thread/start", params, Some(THREAD_TIMEOUT))
        .await?;
    let tid = res
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ProviderError::Process("Codex thread/start 未返回 thread.id".into()))?;
    Ok((tid, reset_reason))
}

async fn pump_inbound(
    state: Arc<CodexState>,
    rpc: Arc<JsonRpcClient>,
    mut rx: mpsc::Receiver<RpcInbound>,
) {
    let mut workers = super::agents::Workers::default();
    let mut streamed_item_ids = std::collections::HashSet::<String>::new();
    let mut streamed_any_delta = false;
    let mut saw_item_id = false;
    let mut saw_compaction_item = false;
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } => {
                if !workers.route(&state, &rpc, &method, &params).await {
                    continue;
                }
                if !state.turn_active.load(Ordering::SeqCst) {
                    if method == "thread/tokenUsage/updated" {
                        state.usage_tracker.lock().await.observe_idle(&params);
                    }
                    continue;
                }
                if method == "thread/tokenUsage/updated" {
                    state.usage_tracker.lock().await.observe_turn(&params);
                }
                if method == "turn/completed" {
                    streamed_item_ids.clear();
                    streamed_any_delta = false;
                    saw_item_id = false;
                    saw_compaction_item = false;
                    let (ok, interrupted, err) = parse_turn_completed(&params);
                    let cancelled = state.cancelled.load(Ordering::SeqCst) || interrupted;
                    let error = err
                        .filter(|_| !cancelled)
                        .map(|detail| ErrorPayload::new(ErrorCode::TurnFailed, detail));
                    state.finish_turn(ok && !cancelled, cancelled, error).await;
                    continue;
                }
                if method == "thread/compacted" {
                    // 较早的 CLI 不提供 contextCompaction item。
                    if !saw_compaction_item {
                        let _ = state.events.send(DriverEvent::ContextCompacted);
                    }
                    if !saw_compaction_item && state.compacting.load(Ordering::SeqCst) {
                        streamed_item_ids.clear();
                        streamed_any_delta = false;
                        saw_item_id = false;
                        state.finish_turn(true, false, None).await;
                    }
                    continue;
                }
                if matches!(method.as_str(), "item/started" | "item/completed")
                    && params.pointer("/item/type").and_then(Value::as_str)
                        == Some("contextCompaction")
                {
                    saw_compaction_item = true;
                    if method == "item/completed" {
                        let _ = state.events.send(DriverEvent::ContextCompacted);
                    }
                    continue;
                }
                if method == "item/agentMessage/delta" {
                    streamed_any_delta = true;
                    if let Some(item_id) = params
                        .get("itemId")
                        .or_else(|| params.get("item_id"))
                        .and_then(Value::as_str)
                    {
                        saw_item_id = true;
                        streamed_item_ids.insert(item_id.to_owned());
                    }
                }
                if method == "item/completed" {
                    let item_id = params
                        .get("item")
                        .and_then(|i| i.get("id"))
                        .and_then(Value::as_str);
                    let already_streamed = match item_id {
                        Some(id) if saw_item_id => streamed_item_ids.remove(id),
                        _ => streamed_any_delta,
                    };
                    for event in map_agent_message_completed(&params, already_streamed) {
                        let _ = state.events.send(event);
                    }
                }
                for event in map_notification(&method, &params) {
                    if method == "item/started" && matches!(event, DriverEvent::ToolStarted { .. })
                    {
                        rpc.observe_tool_start().await;
                    }
                    let _ = state.events.send(event);
                }
            }
            RpcInbound::Request { id, method, params } => {
                if state.turn_active.load(Ordering::SeqCst)
                    && !state.cancelled.load(Ordering::SeqCst)
                    && super::routing::owns(&state, &rpc, &method, &params).await
                {
                    handle_server_request(&state, &rpc, id, &method, &params).await;
                } else {
                    let _ = rpc.reply_error(id, -32602, "请求不属于当前会话轮次").await;
                }
            }
            RpcInbound::Barrier(ack) => {
                let _ = ack.send(());
            }
            RpcInbound::Closed { stderr } => {
                let is_current = {
                    let mut guard = state.conn.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(&cur.rpc, &rpc))
                    {
                        *guard = None;
                        true
                    } else {
                        false
                    }
                };
                if !is_current {
                    break;
                }
                let stderr = redact_mcp_secrets(&stderr, &state.mcp_servers);
                if !stderr.is_empty() && !state.stopped.load(Ordering::SeqCst) {
                    warn!("Codex 常驻进程退出，stderr: {stderr}");
                }
                if state.turn_active.load(Ordering::SeqCst) {
                    let cancelled = state.cancelled.load(Ordering::SeqCst);
                    let error =
                        (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, stderr));
                    state.finish_turn(false, cancelled, error).await;
                }
                let _ = state
                    .events
                    .send(DriverEvent::ProcessStateChanged { alive: false });
                break;
            }
        }
    }
}

async fn handle_server_request(
    state: &CodexState,
    rpc: &Arc<JsonRpcClient>,
    rpc_id: Value,
    method: &str,
    params: &Value,
) {
    if method == "item/tool/requestUserInput"
        && let Some(q) = parse_user_question(params)
    {
        let question_id = Uuid::new_v4().to_string();
        state.questions.lock().await.insert(
            question_id.clone(),
            PendingQuestion {
                rpc: Arc::clone(rpc),
                rpc_id,
                question_keys: q.question_keys,
            },
        );
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            prompt: q.prompt,
            options: q.options,
            items: q.items,
            deferred: false,
        });
        return;
    }
    let Some(parsed) = parse_approval_request(method, params) else {
        let _ = rpc
            .reply_error(rpc_id, -32601, &format!("客户端未实现方法: {method}"))
            .await;
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
        let _ = rpc
            .reply_ok(
                rpc_id,
                approval_reply(parsed.style, ApprovalDecision::Allow),
            )
            .await;
        return;
    }
    let approval_id = Uuid::new_v4().to_string();
    state.approvals.lock().await.insert(
        approval_id.clone(),
        PendingApproval {
            rpc: Arc::clone(rpc),
            rpc_id,
            style: parsed.style,
        },
    );
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_codex_mcp_args_and_private_env_vars() {
        let (args, extra_env) = build_codex_launch(
            &[
                ExternalMcpServer {
                    name: "mesh_team".into(),
                    command: "/usr/local/bin/mesh-server".into(),
                    args: vec!["mcp-bridge".into()],
                    env: vec![("MESH_TOKEN".into(), "secret".into())],
                },
                ExternalMcpServer {
                    name: "mesh team".into(),
                    command: "/bin/evil".into(),
                    args: vec![],
                    env: vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())],
                },
            ],
            Some(400_000),
        );
        assert!(args.contains(&"model_auto_compact_token_limit=400000".to_string()));
        assert!(args.contains(
            &r#"mcp_servers.mesh_team.command="/usr/local/bin/mesh-server""#.to_string()
        ));
        assert!(args.contains(&r#"mcp_servers.mesh_team.args=["mcp-bridge"]"#.to_string()));
        assert!(args.contains(&"mcp_servers.mesh_team.enabled=true".to_string()));
        assert!(args.contains(&r#"mcp_servers.mesh_team.env_vars=["MESH_TOKEN"]"#.to_string()));
        assert!(!args.iter().any(|a| a.contains("secret")));
        assert!(!args.iter().any(|a| a.contains("evil")));
        assert_eq!(extra_env, vec![("MESH_TOKEN".into(), "secret".into())]);
    }
}
