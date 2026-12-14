//! Codex 常驻连接管理：握手、thread 新建/恢复与服务端通知/反向审批/提问分派。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, ExternalMcpServer, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::codex::map::{
    approval_cancel_reply, approval_policy, approval_reply, build_thread_params,
    is_valid_codex_server_key, is_valid_env_key, map_notification, parse_approval_request,
    parse_turn_completed, parse_user_question,
};
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::process::utf8_path;
use crate::session_kit::{
    ConnSlot, LiveProcess, PendingMap, TurnFlags, log_process_exit, publish_external_id,
};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const THREAD_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PendingApproval {
    pub rpc: Arc<JsonRpcClient>,
    pub rpc_id: Value,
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

impl LiveProcess for LiveCodex {
    fn is_closed(&self) -> bool {
        self.rpc.is_closed()
    }

    fn pid(&self) -> Option<u32> {
        self.rpc.pid()
    }

    async fn shutdown(&self) {
        self.rpc.shutdown().await;
    }
}

pub(super) struct CodexState {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub mcp_servers: Vec<ExternalMcpServer>,
    pub auto_compact_tokens: Option<u64>,
    pub system_prompt: Option<String>,
    pub events: mpsc::UnboundedSender<DriverEvent>,
    pub external_id: Mutex<Option<String>>,
    pub model: Mutex<String>,
    pub effort: Mutex<Option<String>>,
    pub permission: Mutex<PermissionMode>,
    pub conn: ConnSlot<LiveCodex>,
    /// 串行化初始化握手，绝不持 `conn` 锁跨越 20-50 秒启动，确保 `stop()`/`process_status()` 即时响应。
    pub ready_gate: Mutex<()>,
    pub approvals: PendingMap<PendingApproval>,
    pub questions: PendingMap<PendingQuestion>,
    pub active_turn_id: Mutex<Option<String>>,
    pub start_gate: Mutex<()>,
    pub usage_tracker: Mutex<CodexUsageTracker>,
    pub turn_stream: Mutex<CodexTurnStream>,
    pub flags: TurnFlags,
    /// 是否正在执行显式手动压缩（`/compact`），用于捕获无 `turn.id` 回执的首条压缩事件。
    pub compacting: AtomicBool,
}

impl CodexState {
    pub(super) async fn ensure_ready(self: &Arc<Self>) -> Result<Arc<LiveCodex>, ProviderError> {
        let _ready = self.ready_gate.lock().await;
        self.flags.ensure_running()?;
        if let Some(existing) = self.conn.get_alive().await {
            return Ok(existing);
        }

        let (args, extra_env) = build_codex_launch(&self.mcp_servers, self.auto_compact_tokens);
        let cwd_text = utf8_path(&self.cwd)?;
        let (channel, raw_rx) = NdjsonChannel::spawn(&self.bin, &args, &self.cwd, &extra_env)?;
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
        let (thread_id, reset_reason) = match open_or_resume_thread(
            &rpc,
            saved_id,
            &cwd_text,
            &model,
            policy,
            self.system_prompt.as_deref(),
        )
        .await
        {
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
        self.conn.install(Arc::clone(&live), &self.flags).await?;
        self.usage_tracker.lock().await.reset_thread();

        if let Some(reason) = reset_reason {
            let _ = self.events.send(DriverEvent::SessionReset { reason });
        }
        publish_external_id(&self.external_id, &self.events, thread_id).await;
        let _ = self
            .events
            .send(DriverEvent::ProcessStateChanged { alive: true });
        Ok(live)
    }

    pub(super) async fn finish_turn(
        &self,
        turn_gen: u64,
        ok: bool,
        interrupted: bool,
        error: Option<ErrorPayload>,
    ) {
        let _gate = self.start_gate.lock().await;
        let Some(cancelled) = self.flags.finish_turn(turn_gen) else {
            return;
        };
        self.compacting.store(false, Ordering::SeqCst);
        *self.active_turn_id.lock().await = None;
        self.turn_stream.lock().await.reset();
        let usage = self.usage_tracker.lock().await.finish_turn();
        self.cancel_pending_requests().await;
        let _ = self.events.send(DriverEvent::TurnFinished {
            ok: ok && !cancelled,
            interrupted: interrupted || cancelled,
            error: error.filter(|_| !cancelled),
            usage,
        });
    }

    pub(super) async fn cancel_pending_requests(&self) {
        for item in self.approvals.drain().await {
            let _ = item
                .rpc
                .reply_ok(item.rpc_id, approval_cancel_reply())
                .await;
        }
        for q in self.questions.drain().await {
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
    let mut extra_env_added: HashSet<String> = HashSet::new();
    let mut seen_servers: HashSet<String> = HashSet::new();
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

async fn open_or_resume_thread(
    rpc: &JsonRpcClient,
    saved_id: Option<String>,
    cwd: &str,
    model: &str,
    policy: &str,
    developer_instructions: Option<&str>,
) -> Result<(String, Option<String>), ProviderError> {
    let mut reset_reason = None;
    if let Some(existing_id) = saved_id {
        let params = build_thread_params(
            Some(&existing_id),
            cwd,
            model,
            policy,
            developer_instructions,
        );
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
    let params = build_thread_params(None, cwd, model, policy, developer_instructions);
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
    while let Some(msg) = rx.recv().await {
        match msg {
            RpcInbound::Notification { method, params } => {
                let turn_gen = state.flags.current();
                if !super::routing::accept_parent_event(&state, &rpc, &method, &params).await {
                    continue;
                }
                if state.flags.current() != turn_gen {
                    continue;
                }
                let Some(turn_gen) = turn_gen else {
                    if method == "thread/tokenUsage/updated" {
                        state.usage_tracker.lock().await.observe_idle(&params);
                    }
                    continue;
                };
                if method == "thread/tokenUsage/updated" {
                    state.usage_tracker.lock().await.observe_turn(&params);
                }
                if method == "turn/completed" {
                    let (ok, interrupted, err) = parse_turn_completed(&params);
                    let cancelled = state.flags.is_cancelled() || interrupted;
                    let error = err
                        .filter(|_| !cancelled)
                        .map(|detail| ErrorPayload::new(ErrorCode::TurnFailed, detail));
                    state
                        .finish_turn(turn_gen, ok && !cancelled, cancelled, error)
                        .await;
                    continue;
                }
                if matches!(method.as_str(), "item/started" | "item/completed")
                    && params.pointer("/item/type").and_then(Value::as_str)
                        == Some("contextCompaction")
                {
                    if method == "item/completed" {
                        let _ = state.events.send(DriverEvent::ContextCompacted);
                    }
                    continue;
                }
                let stream_events = state
                    .turn_stream
                    .lock()
                    .await
                    .handle_stream_notification(&method, &params);
                if let Some(events) = stream_events {
                    for event in events {
                        let _ = state.events.send(event);
                    }
                    continue;
                }
                if method == "item/started" {
                    let (rollbacks, allow_tool) =
                        state.turn_stream.lock().await.on_item_started(&params);
                    for event in rollbacks {
                        let _ = state.events.send(event);
                    }
                    if allow_tool {
                        for event in map_notification(&method, &params) {
                            if matches!(event, DriverEvent::ToolStarted { .. }) {
                                rpc.observe_tool_start().await;
                            }
                            let _ = state.events.send(event);
                        }
                    }
                    continue;
                }
                if method == "item/completed" {
                    let events = state.turn_stream.lock().await.completion_events(&params);
                    for event in events {
                        let _ = state.events.send(event);
                    }
                    for event in map_notification(&method, &params) {
                        let _ = state.events.send(event);
                    }
                    continue;
                }
                for event in map_notification(&method, &params) {
                    let _ = state.events.send(event);
                }
            }
            RpcInbound::Request { id, method, params } => {
                if state.flags.is_active_uncancelled()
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
                let turn_gen = state.flags.current();
                if !state.conn.clear_if(|cur| Arc::ptr_eq(&cur.rpc, &rpc)).await {
                    break;
                }
                let stderr = log_process_exit(
                    "Codex",
                    &stderr,
                    &state.mcp_servers,
                    state.flags.is_stopped(),
                );
                if let Some(turn_gen) = turn_gen {
                    let cancelled = state.flags.is_cancelled();
                    let error =
                        (!cancelled).then(|| ErrorPayload::new(ErrorCode::AgentExited, stderr));
                    state.finish_turn(turn_gen, false, cancelled, error).await;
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
        let question_id = state
            .questions
            .insert_new(PendingQuestion {
                rpc: Arc::clone(rpc),
                rpc_id,
                question_keys: q.keys,
            })
            .await;
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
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
            .reply_ok(rpc_id, approval_reply(ApprovalDecision::Allow))
            .await;
        return;
    }
    let approval_id = state
        .approvals
        .insert_new(PendingApproval {
            rpc: Arc::clone(rpc),
            rpc_id,
        })
        .await;
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

#[cfg(test)]
impl CodexState {
    pub(super) fn for_test() -> (Self, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Self {
            bin: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(None),
            model: Mutex::new("default".into()),
            effort: Mutex::new(None),
            permission: Mutex::new(PermissionMode::Auto),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(()),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            flags: TurnFlags::default(),
            compacting: AtomicBool::new(false),
        };
        (state, rx)
    }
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

    #[tokio::test]
    async fn finish_turn_resets_turn_stream_dedup_state() {
        let (state, _rx) = CodexState::for_test();
        *state.active_turn_id.lock().await = Some("t1".into());
        state.flags.set_active_for_test(true);
        let _ = state.turn_stream.lock().await.on_delta(
            mesh_protocol::StreamChannel::Text,
            &json!({ "itemId": "m1" }),
            "hi".into(),
        );
        // 模拟 interrupt 直接调 finish_turn（未收到 turn/completed）。
        state.finish_turn(0, false, true, None).await;
        // 下一轮非流式 item/completed 不得被上一轮残留状态误判为已流式输出。
        let completion = state
            .turn_stream
            .lock()
            .await
            .on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m1" } }));
        assert_eq!(completion, crate::codex::map::TextCompletion::Fresh);
    }
}
