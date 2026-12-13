//! ACP `DriverSession` 实现：后台预热、轮次执行、图片透传、交互审批回包与原生打断。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mesh_protocol::{ApprovalDecision, ErrorCode, ErrorPayload, PermissionMode, TurnUsage};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

use crate::acp::AcpAdapter;
use crate::acp::conn::{AcpState, DesiredModel};
use crate::acp::map::{build_prompt_blocks_with_runtime, parse_prompt_usage, permission_outcome};
use crate::acp::models::AcpModel;
use crate::acp::prompt::ActivePrompt;
use crate::process::redact_mcp_secrets;
use crate::session_kit::{ConnSlot, PendingMap, STOP_DRAIN_TIMEOUT, TurnFlags, trim_non_empty};
use crate::traits::{
    DriverEvent, DriverProcessStatus, DriverSession, ProviderError, SessionLaunchSpec, TurnInput,
};

/// 对外暴露的 ACP 常驻会话句柄。
pub(crate) struct AcpSession {
    state: Arc<AcpState>,
}

impl AcpSession {
    pub(crate) fn open(
        adapter: Arc<dyn AcpAdapter>,
        cached_models: Arc<Mutex<Vec<AcpModel>>>,
        spec: SessionLaunchSpec,
    ) -> Result<(Self, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Arc::new(AcpState {
            adapter,
            cached_models,
            cwd: spec.cwd,
            mcp_servers: spec.mcp_servers,
            system_prompt: trim_non_empty(spec.system_prompt.as_deref()),
            events,
            external_id: Mutex::new(trim_non_empty(spec.external_id.as_deref())),
            desired_model: Mutex::new(DesiredModel {
                model: spec.model,
                effort: spec.effort,
                fast: spec.fast,
                thinking: spec.thinking,
                context_tier: spec.context_tier,
            }),
            known_models: Mutex::new(Vec::new()),
            permission: Mutex::new(spec.permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            flags: TurnFlags::default(),
            active_prompt: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        });

        let warm = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = warm.ensure_ready().await {
                debug!("ACP 后台预热未就绪，将在首轮发送时重试: {err}");
            }
        });

        Ok((Self { state }, rx))
    }
}

#[async_trait]
impl DriverSession for AcpSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.state.flags.try_begin_turn()?;
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            run_turn(state, input).await;
        });
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        let pending = self
            .state
            .approvals
            .take(approval_id, "未找到待处理的审批请求")
            .await?;
        if decision == ApprovalDecision::Allow && pending.allow_is_always {
            self.state.used_allow_always.store(true, Ordering::SeqCst);
        }
        let outcome = permission_outcome(
            decision,
            pending.allow_option_id.as_deref(),
            pending.deny_option_id.as_deref(),
        );
        pending.rpc.reply_ok(pending.rpc_id, outcome).await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        if !self.state.flags.mark_cancelled() {
            return Ok(());
        }
        if let Some(prompt) = self.state.active_prompt.lock().await.as_mut() {
            prompt.discard_error_frame();
        }
        self.state.cancel_pending_approvals().await;
        if let Some(live) = self.state.conn.get_alive().await {
            let children = live.rpc.turn_children().await;
            let _ = live
                .rpc
                .notify("session/cancel", json!({ "sessionId": live.session_id }))
                .await;
            if let Some(children) = children {
                children.reap().await;
            }
        }
        Ok(())
    }

    async fn set_model(
        &self,
        model: &str,
        effort: Option<&str>,
        fast: bool,
        thinking: bool,
        context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        *self.state.desired_model.lock().await = DesiredModel {
            model: model.to_string(),
            effort: effort.map(str::to_string),
            fast,
            thinking,
            context_tier: context_tier.map(str::to_string),
        };
        if !self.state.flags.is_active()
            && let Some(live) = self.state.conn.get_alive().await
        {
            self.state.sync_model(&live).await?;
        }
        Ok(())
    }

    async fn set_permission(&self, permission: PermissionMode) -> Result<(), ProviderError> {
        *self.state.permission.lock().await = permission;
        if !self.state.flags.is_active() {
            self.state.reset_allow_always_conn().await;
        }
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        if !self.state.adapter.native_compact() {
            return Err(ProviderError::Unsupported(
                "当前 Agent 不支持原生手动压缩".into(),
            ));
        }
        self.send_turn(TurnInput::text("/compact")).await
    }

    async fn process_status(&self) -> DriverProcessStatus {
        self.state.conn.process_status().await
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        self.state.ensure_ready().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        self.state.flags.mark_stopped();
        self.state.active_prompt.lock().await.take();
        let _ =
            tokio::time::timeout(STOP_DRAIN_TIMEOUT, self.state.cancel_pending_approvals()).await;
        self.state.conn.shutdown().await;
        Ok(())
    }
}

async fn run_turn(state: Arc<AcpState>, input: TurnInput) {
    let outcome = execute_turn(&state, &input).await;
    let prompt = state.active_prompt.lock().await.take();
    state.cancel_pending_approvals().await;

    let (ok, interrupted, error, usage) = match outcome {
        Ok((stop_reason, usage)) if stop_reason == "cancelled" || state.flags.is_cancelled() => {
            (false, true, None, usage)
        }
        Ok((_, usage)) => {
            let error = prompt.and_then(ActivePrompt::finish).map(|frame| {
                ErrorPayload::new(
                    frame.code,
                    redact_mcp_secrets(frame.detail.trim(), &state.mcp_servers),
                )
            });
            (error.is_none(), false, error, usage)
        }
        Err(_) if state.flags.is_cancelled() => (false, true, None, None),
        Err(err) => {
            let conn_closed = match prompt.as_ref() {
                Some(p) => p.connection_closed(),
                None => {
                    matches!(err, ProviderError::Process(_))
                        && state.conn.get_alive().await.is_none()
                }
            };
            let error = if let Some(frame) = prompt.and_then(ActivePrompt::take_error_frame) {
                ErrorPayload::new(
                    frame.code,
                    redact_mcp_secrets(frame.detail.trim(), &state.mcp_servers),
                )
            } else {
                let code = if conn_closed {
                    ErrorCode::AgentConnection
                } else {
                    ErrorCode::TurnFailed
                };
                let detail = redact_mcp_secrets(&err.to_string(), &state.mcp_servers);
                ErrorPayload::new(code, detail)
            };
            (false, false, Some(error), None)
        }
    };
    if ok && let Some(live) = state.conn.get().await {
        *live.pending_runtime_prompt.lock().await = None;
    }
    // 若本轮在 Ask 模式下批准过 `allow_always`，或轮中从 Auto 切回 Ask，必须在释放 turn_active 前关闭连接清除永久放行缓存。
    state.reset_allow_always_conn().await;
    state.flags.finish_turn();
    let _ = state.events.send(DriverEvent::TurnFinished {
        ok,
        interrupted,
        error,
        usage,
    });
}

async fn execute_turn(
    state: &Arc<AcpState>,
    input: &TurnInput,
) -> Result<(String, Option<TurnUsage>), ProviderError> {
    state.reset_allow_always_conn().await;
    let live = state.ensure_ready().await?;
    if state.flags.is_cancelled() {
        return Ok(("cancelled".into(), None));
    }
    state.sync_model(&live).await?;
    // 复用常驻连接开始新一轮前，先排空上一轮迟到或空闲期间的入站帧，防止串入本轮。
    live.rpc.flush_inbound().await?;
    live.rpc.begin_turn().await;
    if state.flags.is_cancelled() {
        return Ok(("cancelled".into(), None));
    }
    *state.active_prompt.lock().await = Some(ActivePrompt::new(
        Arc::clone(&live.rpc),
        live.session_id.clone(),
        state.events.clone(),
    ));

    let runtime_prompt = live.pending_runtime_prompt.lock().await.clone();
    let res = live
        .rpc
        .call(
            "session/prompt",
            json!({
                "sessionId": live.session_id,
                "prompt": build_prompt_blocks_with_runtime(input, runtime_prompt.as_deref()),
            }),
            None,
        )
        .await?;
    // 通过入站栅栏确保 session/prompt 回包前排队的尾帧 session/update 全部处理完毕，再判定本轮结果。
    live.rpc.flush_inbound().await?;
    let reason = res
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_string();
    let usage = parse_prompt_usage(&res);
    Ok((reason, usage))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use mesh_protocol::{ProviderInfo, ProviderKind};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::acp::conn::{LiveConn, pump_inbound};
    use crate::session_kit::unavailable_provider_info;
    use crate::stdio::jsonrpc::JsonRpcClient;
    use crate::stdio::ndjson::NdjsonChannel;

    struct StubAdapter;

    #[async_trait]
    impl AcpAdapter for StubAdapter {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Cursor
        }

        async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
            (
                unavailable_provider_info(ProviderKind::Cursor, "Stub", "ACP"),
                Vec::new(),
            )
        }

        fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
            Err(ProviderError::Unavailable("test stub".into()))
        }
    }

    async fn setup_session(
        permission: PermissionMode,
    ) -> (
        AcpSession,
        mpsc::UnboundedReceiver<DriverEvent>,
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
        let (rpc, inbound_rx) = JsonRpcClient::new(ch, raw_rx);
        let rpc = Arc::new(rpc);
        let (events, rx) = mpsc::unbounded_channel();
        let state = Arc::new(AcpState {
            adapter: Arc::new(StubAdapter),
            cached_models: Arc::new(Mutex::new(Vec::new())),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            system_prompt: None,
            events,
            external_id: Mutex::new(Some("sid-1".into())),
            desired_model: Mutex::new(DesiredModel {
                model: "default".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
            }),
            known_models: Mutex::new(Vec::new()),
            permission: Mutex::new(permission),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            flags: TurnFlags::default(),
            active_prompt: Mutex::new(None),
            used_allow_always: AtomicBool::new(false),
        });
        state
            .conn
            .set(Arc::new(LiveConn::for_test(
                Arc::clone(&rpc),
                "sid-1".into(),
            )))
            .await;
        tokio::spawn(pump_inbound(Arc::clone(&state), rpc, inbound_rx));
        (AcpSession { state }, rx, BufReader::new(sr).lines(), sw)
    }

    async fn send_json<W: AsyncWriteExt + Unpin>(w: &mut W, value: &Value) {
        let line = format!("{}\n", serde_json::to_string(value).expect("ser"));
        w.write_all(line.as_bytes()).await.expect("write");
        w.flush().await.expect("flush");
    }

    async fn recv_json<R: tokio::io::AsyncRead + Unpin>(
        lines: &mut tokio::io::Lines<BufReader<R>>,
    ) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .expect("read timeout")
            .expect("read err")
            .expect("eof");
        serde_json::from_str(&line).expect("parse")
    }

    async fn recv_event(rx: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("event timeout")
            .expect("event closed")
    }

    async fn send_perm_request<W: AsyncWriteExt + Unpin>(
        w: &mut W,
        id: u64,
        option_id: &str,
        kind: &str,
    ) {
        send_json(
            w,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sid-1",
                    "toolCall": { "kind": "execute", "title": "echo hi" },
                    "options": [{ "optionId": option_id, "kind": kind }]
                }
            }),
        )
        .await;
    }

    async fn finish_prompt<W: AsyncWriteExt + Unpin>(w: &mut W, prompt_id: &Value) {
        send_json(
            w,
            &json!({ "jsonrpc": "2.0", "id": prompt_id, "result": { "stopReason": "end_turn" } }),
        )
        .await;
    }

    #[tokio::test]
    async fn ask_mode_allow_always_resets_conn_on_turn_finish() {
        let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Ask).await;
        session
            .send_turn(TurnInput::text("run"))
            .await
            .expect("send_turn");
        let prompt_req = recv_json(&mut srv_in).await;
        assert_eq!(prompt_req["method"], "session/prompt");

        // 服务端仅提供 allow_always，用户在 Ask 模式下批准后，轮末必须关闭连接清除永久放行缓存。
        send_perm_request(&mut srv_out, 77, "always", "allow_always").await;
        let approval_id = match recv_event(&mut rx).await {
            DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
            other => panic!("期望审批请求，实际 {other:?}"),
        };
        session
            .respond_approval(&approval_id, ApprovalDecision::Allow)
            .await
            .expect("respond approval");
        let perm_reply = recv_json(&mut srv_in).await;
        assert_eq!(perm_reply["id"], 77);
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

        finish_prompt(&mut srv_out, &prompt_req["id"]).await;
        assert!(matches!(
            recv_event(&mut rx).await,
            DriverEvent::TurnFinished { ok: true, .. }
        ));
        assert!(
            !session.process_status().await.alive,
            "Ask 模式放行 allow_always 后，轮末必须立即关闭连接"
        );
        assert!(session.state.conn.get().await.is_none());
    }

    #[tokio::test]
    async fn auto_allow_always_switched_to_ask_mid_turn_resets_conn_in_run_turn() {
        let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Auto).await;
        session
            .send_turn(TurnInput::text("auto run"))
            .await
            .expect("send_turn");
        let prompt_req = recv_json(&mut srv_in).await;

        send_perm_request(&mut srv_out, 88, "always", "allow_always").await;
        let perm_reply = recv_json(&mut srv_in).await;
        assert_eq!(perm_reply["id"], 88);
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "always");

        // 轮次进行中从 Auto 切回 Ask：此时不断开正在跑的连接，留待 run_turn 收尾前立即释放。
        session
            .set_permission(PermissionMode::Ask)
            .await
            .expect("switch to ask");
        assert!(session.process_status().await.alive);

        finish_prompt(&mut srv_out, &prompt_req["id"]).await;
        assert!(matches!(
            recv_event(&mut rx).await,
            DriverEvent::TurnFinished { ok: true, .. }
        ));
        assert!(
            !session.process_status().await.alive,
            "轮中切回 Ask 后，run_turn 收尾必须真正复位连接"
        );
    }

    #[tokio::test]
    async fn ask_mode_allow_once_keeps_conn_alive() {
        let (session, mut rx, mut srv_in, mut srv_out) = setup_session(PermissionMode::Ask).await;
        session
            .send_turn(TurnInput::text("once"))
            .await
            .expect("send_turn");
        let prompt_req = recv_json(&mut srv_in).await;

        send_perm_request(&mut srv_out, 99, "once", "allow_once").await;
        let approval_id = match recv_event(&mut rx).await {
            DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
            other => panic!("期望审批请求，实际 {other:?}"),
        };
        session
            .respond_approval(&approval_id, ApprovalDecision::Allow)
            .await
            .expect("respond");
        let _ = recv_json(&mut srv_in).await;
        finish_prompt(&mut srv_out, &prompt_req["id"]).await;
        assert!(matches!(
            recv_event(&mut rx).await,
            DriverEvent::TurnFinished { ok: true, .. }
        ));
        assert!(session.process_status().await.alive);
        session.stop().await.expect("stop");
    }
}
