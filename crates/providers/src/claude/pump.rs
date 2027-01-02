//! Claude Code 入站消息泵与双向控制请求/响应调度。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

use crate::claude::conn::{ClaudeState, ControlWaiter, PendingApproval, PendingQuestion};
use crate::claude::control::{
    CONTROL_ERROR_PREFIX, RESULT_ERROR_PREFIX, build_control_error, build_control_request,
    build_permission_response, build_unhandled_response, exit_reason, is_question_tool,
    parse_can_use_tool_raw, parse_control_approval, parse_control_question, result_error_with_code,
};
use crate::claude::result_class::classify_result;
use crate::claude::steer::HeldResult;
use crate::json_util::str_field;
use crate::process::PrivateTempFile;
use crate::redact::redact_mcp_secrets;
use crate::session_kit::{ConnClosed, on_conn_closed};
use crate::stdio::ndjson::{BoundedRx, NdjsonChannel};
use crate::traits::{DriverEvent, ProviderError};

#[cfg(not(test))]
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_ERROR_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HandshakeState {
    Pending,
    Error(String),
    Drained,
}

/// 握手期与入站泵共享的错误槽：捕获早于 `initialize` 写完或通道关闭前到达的 `result` 错误，
/// 并经 `watch` 通道让写失败/断链路径有界等待入站泵离开 `Pending`，避免竞态退化为泛化错误。
pub(super) struct HandshakeErrorSlot {
    tx: watch::Sender<HandshakeState>,
}

impl HandshakeErrorSlot {
    fn new() -> Self {
        let (tx, _) = watch::channel(HandshakeState::Pending);
        Self { tx }
    }

    pub(super) fn set_error(&self, reason: String) {
        self.tx.send_if_modified(|state| {
            if matches!(state, HandshakeState::Error(_)) {
                false
            } else {
                *state = HandshakeState::Error(reason);
                true
            }
        });
    }

    pub(super) fn mark_drained(&self) {
        self.tx.send_if_modified(|state| {
            if matches!(state, HandshakeState::Pending) {
                *state = HandshakeState::Drained;
                true
            } else {
                false
            }
        });
    }

    fn current_error(&self) -> Option<String> {
        match &*self.tx.borrow() {
            HandshakeState::Error(reason) => Some(reason.clone()),
            HandshakeState::Pending | HandshakeState::Drained => None,
        }
    }

    async fn wait_error(&self, limit: Duration) -> Option<String> {
        let mut rx = self.tx.subscribe();
        let _ = tokio::time::timeout(
            limit,
            rx.wait_for(|state| !matches!(state, HandshakeState::Pending)),
        )
        .await;
        match &*rx.borrow() {
            HandshakeState::Error(reason) => Some(reason.clone()),
            HandshakeState::Pending | HandshakeState::Drained => None,
        }
    }
}

pub(super) fn new_handshake_error_slot() -> Arc<HandshakeErrorSlot> {
    Arc::new(HandshakeErrorSlot::new())
}

fn read_handshake_error(slot: Option<&Arc<HandshakeErrorSlot>>) -> Option<String> {
    slot.and_then(|s| s.current_error())
}

async fn await_handshake_error(slot: Option<&Arc<HandshakeErrorSlot>>) -> Option<String> {
    let slot = slot?;
    slot.wait_error(HANDSHAKE_ERROR_WAIT).await
}

impl ClaudeState {
    /// 发送控制请求并等待匹配 `request_id` 的 `control_response`，取消/超时自动回收等待项。
    pub(super) async fn send_control(
        &self,
        channel: &Arc<NdjsonChannel>,
        request: Value,
    ) -> Result<Value, ProviderError> {
        self.send_control_with_slot(channel, request, None).await
    }

    /// 发送控制请求并关联可选握手错误槽；写失败或通道断链时优先读取握手前 `result` 错误与已送达回包。
    pub(super) async fn send_control_with_slot(
        &self,
        channel: &Arc<NdjsonChannel>,
        request: Value,
        handshake_error: Option<&Arc<HandshakeErrorSlot>>,
    ) -> Result<Value, ProviderError> {
        struct WaiterGuard<'a> {
            waiters: &'a SyncMutex<std::collections::HashMap<String, ControlWaiter>>,
            req_id: Option<String>,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.req_id.take() {
                    self.waiters
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                }
            }
        }
        if let Some(reason) = read_handshake_error(handshake_error) {
            return Err(ProviderError::Process(reason));
        }
        let req_id = Uuid::new_v4().to_string();
        let owner_ptr = Arc::as_ptr(channel) as usize;
        let (tx, mut rx) = oneshot::channel();
        self.control_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.clone(), (owner_ptr, tx));
        let mut guard = WaiterGuard {
            waiters: &self.control_waiters,
            req_id: Some(req_id.clone()),
        };
        // 注册 waiter 后二次检查错误槽，彻底封闭与 `pump_claude` 落槽唤醒之间的竞态窗口。
        if let Some(reason) = read_handshake_error(handshake_error) {
            return Err(ProviderError::Process(reason));
        }
        let is_init = request.get("subtype").and_then(Value::as_str) == Some("initialize");
        let frame = build_control_request(&req_id, request);
        if let Err(err) = channel.send(&frame).await {
            if let Some(reason) = read_handshake_error(handshake_error) {
                return Err(ProviderError::Process(reason));
            }
            if let Ok(result) = rx.try_recv() {
                guard.req_id = None;
                return result;
            }
            if let Some(reason) = await_handshake_error(handshake_error).await {
                return Err(ProviderError::Process(reason));
            }
            if let Ok(result) = rx.try_recv() {
                guard.req_id = None;
                return result;
            }
            if channel.is_closed() {
                let stderr = channel.stderr_snapshot().await;
                if let Some(reason) = read_handshake_error(handshake_error) {
                    return Err(ProviderError::Process(reason));
                }
                if let Ok(result) = rx.try_recv() {
                    guard.req_id = None;
                    return result;
                }
                return Err(ProviderError::Process(exit_reason(
                    &stderr,
                    &self.mcp_servers,
                )));
            }
            let stderr = channel.stderr_snapshot().await;
            if !stderr.is_empty() && is_init {
                return Err(ProviderError::Process(exit_reason(
                    &stderr,
                    &self.mcp_servers,
                )));
            }
            return Err(err);
        }
        match tokio::time::timeout(CONTROL_TIMEOUT, &mut rx).await {
            Ok(Ok(result)) => {
                guard.req_id = None;
                result
            }
            Ok(Err(_)) => {
                if let Some(reason) = await_handshake_error(handshake_error).await {
                    return Err(ProviderError::Process(reason));
                }
                if channel.is_closed() {
                    let stderr = channel.stderr_snapshot().await;
                    return Err(ProviderError::Process(exit_reason(
                        &stderr,
                        &self.mcp_servers,
                    )));
                }
                Err(ProviderError::Process(
                    "等待 Claude 控制回包时通道断开".into(),
                ))
            }
            Err(_) => {
                if let Some(reason) = read_handshake_error(handshake_error) {
                    return Err(ProviderError::Process(reason));
                }
                Err(ProviderError::Process("等待 Claude 控制回包超时".into()))
            }
        }
    }
}

pub(super) async fn pump_claude(
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    mut rx: BoundedRx<Value>,
    mut activate_rx: oneshot::Receiver<()>,
    handshake_error: Arc<HandshakeErrorSlot>,
    _mcp_file: Option<PrivateTempFile>,
) {
    let mut quota_generation = None;
    let mut pending_init: Option<Value> = None;
    loop {
        let next = if quota_generation.is_some() {
            rx.recv().await
        } else {
            tokio::select! {
                biased;
                res = &mut activate_rx => {
                    if res.is_ok() {
                        quota_generation = Some(state.init_cache.quota_generation());
                        handshake_error.mark_drained();
                        if let Some(init_msg) = pending_init.take()
                            && !handle_inbound_message(&state, &channel, &init_msg).await
                        {
                            break;
                        }
                        continue;
                    }
                    // 握手任务被取消，立即回收进程并释放临时 MCP 文件。
                    handshake_error.mark_drained();
                    channel.shutdown().await;
                    break;
                }
                msg = rx.recv() => msg,
            }
        };
        let Some(msg) = next else {
            break;
        };
        let Some(generation) = quota_generation else {
            match str_field(&msg, "type") {
                Some("control_response") => resolve_control_response(&state, &channel, &msg).await,
                Some("system") if str_field(&msg, "subtype") == Some("init") => {
                    pending_init = Some(msg);
                }
                Some("result") => {
                    let cls = classify_result(&msg);
                    if cls.is_error {
                        let detail = redact_mcp_secrets(
                            cls.message.as_deref().unwrap_or("未知错误"),
                            &state.mcp_servers,
                        );
                        let reason = format!("{RESULT_ERROR_PREFIX}: {detail}");
                        handshake_error.set_error(reason.clone());
                        wake_control_waiters_with_reason(&state, &channel, reason);
                        channel.shutdown().await;
                        break;
                    }
                }
                Some("control_request") => reject_control_request(&state, &channel, &msg).await,
                _ => {}
            }
            continue;
        };
        state.observe_quota(&channel, generation, &msg).await;
        if !handle_inbound_message(&state, &channel, &msg).await {
            break;
        }
    }
    handshake_error.mark_drained();

    let raw_stderr = channel.stderr_snapshot().await;
    let reason = read_handshake_error(Some(&handshake_error))
        .unwrap_or_else(|| exit_reason(&raw_stderr, &state.mcp_servers));
    wake_control_waiters_with_reason(&state, &channel, reason);
    let _owned = on_conn_closed(
        &state.channel,
        |cur| Arc::ptr_eq(cur, &channel),
        ConnClosed {
            driver: "Claude",
            stderr: &raw_stderr,
            mcp_servers: &state.mcp_servers,
            flags: &state.flags,
            events: &state.events,
        },
        |turn_gen, cancelled, error| {
            state.finish_turn_for_conn(turn_gen, &channel, false, cancelled, error, None)
        },
    )
    .await;
    // 即使旧连接未绑活跃轮次或已被替换，也只取消仍归属该退出通道的待决审批与提问。
    state.cancel_pending_requests(Some(&channel), false).await;
}

/// 仅唤醒归属退出通道的控制请求，杜绝旧通道退出误杀新通道正在进行的 initialize 握手。
fn wake_control_waiters_with_reason(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    reason: String,
) {
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let mut waiters = state
        .control_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut to_wake = Vec::new();
    let taken = std::mem::take(&mut *waiters);
    for (k, (ptr, tx)) in taken {
        if ptr == owner_ptr {
            to_wake.push(tx);
        } else {
            waiters.insert(k, (ptr, tx));
        }
    }
    drop(waiters);
    for waiter in to_wake {
        let _ = waiter.send(Err(ProviderError::Process(reason.clone())));
    }
}

async fn resolve_control_response(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    let Some(resp) = msg.get("response") else {
        return;
    };
    let Some(req_id) = resp
        .get("request_id")
        .or_else(|| msg.get("request_id"))
        .and_then(Value::as_str)
    else {
        return;
    };
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let waiter = {
        let mut waiters = state
            .control_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if waiters
            .get(req_id)
            .is_some_and(|(ptr, _)| *ptr == owner_ptr)
        {
            waiters.remove(req_id).map(|(_, tx)| tx)
        } else {
            None
        }
    };
    let Some(waiter) = waiter else {
        return;
    };
    if resp.get("subtype").and_then(Value::as_str) == Some("error") {
        let detail = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude 控制指令被拒绝");
        let detail = redact_mcp_secrets(detail, &state.mcp_servers);
        // 统一附加 CONTROL_ERROR_PREFIX，使 `--resume` 经 control_response 报缺失时可命中回退（V50-737）。
        let _ = waiter.send(Err(ProviderError::Process(format!(
            "{CONTROL_ERROR_PREFIX}: {detail}"
        ))));
    } else {
        let _ = waiter.send(Ok(resp.clone()));
    }
}

async fn reject_control_request(state: &ClaudeState, channel: &Arc<NdjsonChannel>, msg: &Value) {
    let reply = if let Some((request_id, _, input)) = parse_can_use_tool_raw(msg) {
        if state.flags.is_cancelled() {
            build_permission_response(&request_id, ApprovalDecision::Deny, &input, true)
        } else {
            build_unhandled_response(&request_id)
        }
    } else if let Some(rid) = msg.get("request_id").and_then(Value::as_str) {
        build_control_error(rid, "客户端未实现该控制请求")
    } else {
        return;
    };
    let _ = channel.send(&reply).await;
}

/// 两轮之间后台子代理的工具请求：全自动时照常放行，其余情况没有轮次能展示审批。
async fn allow_background_agent(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) -> bool {
    if state.flags.is_active()
        || state.flags.is_cancelled()
        || msg.pointer("/request/agent_id").is_none_or(Value::is_null)
        || *state.permission.lock().await != PermissionMode::Auto
    {
        return false;
    }
    let Some((request_id, tool, input)) = parse_can_use_tool_raw(msg) else {
        return false;
    };
    if is_question_tool(tool) {
        return false;
    }
    let reply = build_permission_response(&request_id, ApprovalDecision::Allow, &input, false);
    let _ = channel.send(&reply).await;
    true
}

/// CLI 在两轮之间自己开跑（如它自带的后台任务完成）：当作新的一轮接住。
/// 用户停止后不再自动开跑，直接打断，等用户下一条消息。
async fn adopt_self_turn(state: &ClaudeState, channel: &Arc<NdjsonChannel>) {
    let adopted = {
        let mut sent = state.sent_turn.lock().await;
        if state.flags.is_active() || state.flags.is_stopped() {
            return;
        }
        if state.flags.is_cancelled() {
            false
        } else {
            let Ok(turn_gen) = state.flags.try_begin_turn() else {
                return;
            };
            if state
                .channel
                .bind_turn(channel, &state.flags, turn_gen)
                .await
                .is_none()
            {
                state.flags.finish_turn(turn_gen);
                return;
            }
            let applied = state.model_state.lock().await.applied_model.clone();
            {
                let mut parser = state.parser.lock().await;
                parser.reset_turn();
                parser.applied_model = applied;
            }
            state.steer_ledger().begin_self(turn_gen);
            *sent = turn_gen;
            let _ = state.events.send(DriverEvent::SelfTurnStarted);
            true
        }
    };
    if adopted {
        channel.begin_turn().await;
    } else {
        let id = Uuid::new_v4().to_string();
        let stop = build_control_request(&id, json!({ "subtype": "interrupt" }));
        let _ = channel.send(&stop).await;
    }
}

async fn active_control_turn(state: &ClaudeState, conn_gen: u64) -> Option<u64> {
    let sent_turn = *state.sent_turn.lock().await;
    state
        .flags
        .current_and_cancelled_for_conn(conn_gen)
        .filter(|(g, cancelled)| sent_turn == *g && !cancelled && !state.flags.is_stopped())
        .map(|(g, _)| g)
}

fn is_turn_active_for_conn(state: &ClaudeState, conn_gen: u64, turn_gen: u64) -> bool {
    state
        .flags
        .current_and_cancelled_for_conn(conn_gen)
        .is_some_and(|(g, cancelled)| g == turn_gen && !cancelled)
        && !state.flags.is_stopped()
}

async fn handle_control_request(
    state: &ClaudeState,
    channel: &Arc<NdjsonChannel>,
    conn_gen: u64,
    msg: &Value,
) {
    let Some(turn_gen) = active_control_turn(state, conn_gen).await else {
        if allow_background_agent(state, channel, msg).await {
            return;
        }
        reject_control_request(state, channel, msg).await;
        return;
    };
    struct IdGuard<'a>(&'a ClaudeState, &'a Arc<NdjsonChannel>, Option<String>);
    impl Drop for IdGuard<'_> {
        fn drop(&mut self) {
            if let Some(id) = self.2.take() {
                self.0.release_control_id(self.1, &id);
            }
        }
    }
    let owner_ptr = Arc::as_ptr(channel) as usize;
    let raw_req_id = parse_can_use_tool_raw(msg).map(|(id, _, _)| id);
    if let Some(ref req_id) = raw_req_id
        && !state
            .in_flight_control_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((owner_ptr, req_id.clone()))
    {
        // 重复的在途 request_id 直接忽略，避免生成多张审批/提问卡或重复写回响应（V50-738）。
        return;
    }
    let mut id_guard = IdGuard(state, channel, raw_req_id);
    if let Some(parsed_q) = parse_control_question(msg) {
        let pending = PendingQuestion {
            channel: Arc::clone(channel),
            request_id: parsed_q.request_id,
            question: parsed_q.parsed.clone(),
            input: parsed_q.input,
            turn_gen,
        };
        let Some(question_id) = state
            .questions
            .insert_if(
                || is_turn_active_for_conn(state, conn_gen, turn_gen),
                pending,
            )
            .await
        else {
            reject_control_request(state, channel, msg).await;
            return;
        };
        id_guard.2 = None;
        let _ = state.events.send(DriverEvent::QuestionRequested {
            question_id,
            items: parsed_q.parsed.items,
            deferred: false,
        });
        return;
    }
    // 命中提问工具但载荷无法解析时直接回退拒绝，绝不允许落入普通审批或 Auto 自动放行；
    // 返回后由 `id_guard` 立即释放 `request_id`，避免同轮复用/重试被静默吞掉。
    if let Some((request_id, tool_name, input)) = parse_can_use_tool_raw(msg)
        && is_question_tool(tool_name)
    {
        let reply = build_permission_response(&request_id, ApprovalDecision::Deny, &input, false);
        let _ = channel.send(&reply).await;
        return;
    }
    let Some(parsed) = parse_control_approval(msg) else {
        reject_control_request(state, channel, msg).await;
        return;
    };
    if *state.permission.lock().await == PermissionMode::Auto {
        if !is_turn_active_for_conn(state, conn_gen, turn_gen) {
            reject_control_request(state, channel, msg).await;
            return;
        }
        let reply = build_permission_response(
            &parsed.request_id,
            ApprovalDecision::Allow,
            &parsed.input,
            false,
        );
        let _ = channel.send(&reply).await;
        return;
    }
    let pending = PendingApproval {
        channel: Arc::clone(channel),
        request_id: parsed.request_id,
        input: parsed.input,
        turn_gen,
    };
    let Some(approval_id) = state
        .approvals
        .insert_if(
            || is_turn_active_for_conn(state, conn_gen, turn_gen),
            pending,
        )
        .await
    else {
        reject_control_request(state, channel, msg).await;
        return;
    };
    id_guard.2 = None;
    let _ = state.events.send(DriverEvent::ApprovalRequested {
        approval_id,
        tool_name: parsed.tool_name,
        summary: parsed.summary,
        detail: parsed.detail,
    });
}

pub(super) async fn handle_inbound_message(
    state: &Arc<ClaudeState>,
    channel: &Arc<NdjsonChannel>,
    msg: &Value,
) -> bool {
    let msg_type = str_field(msg, "type");
    if msg_type == Some("control_response") {
        resolve_control_response(state, channel, msg).await;
        return true;
    }
    let Some(conn_gen) = state.channel.generation_of(channel).await else {
        if msg_type == Some("control_request") {
            reject_control_request(state, channel, msg).await;
        }
        return true;
    };
    if msg_type == Some("control_request") {
        handle_control_request(state, channel, conn_gen, msg).await;
        return true;
    }
    if msg_type == Some("command_lifecycle") {
        state.on_command_lifecycle(conn_gen, msg).await;
        return true;
    }
    if msg_type == Some("system") {
        match str_field(msg, "subtype") {
            Some("background_tasks_changed") => {
                let running = msg
                    .get("tasks")
                    .and_then(Value::as_array)
                    .is_some_and(|tasks| !tasks.is_empty());
                state.background_tasks.store(running, Ordering::SeqCst);
            }
            Some("status") if str_field(msg, "status") == Some("requesting") => {
                adopt_self_turn(state, channel).await;
            }
            _ => {}
        }
    }
    let turn_state = state.flags.current_and_cancelled_for_conn(conn_gen);
    let turn_gen = turn_state.map(|(g, _)| g);
    let cancelled = turn_state.is_some_and(|(_, c)| c) || state.flags.is_stopped();
    let is_init = msg_type == Some("system") && str_field(msg, "subtype") == Some("init");
    if is_init {
        state.steer_ledger().segment_started();
    }
    if !is_init
        && (turn_gen.is_none()
            || (cancelled && !matches!(msg_type, Some("result" | "user")))
            || Some(*state.sent_turn.lock().await) != turn_gen
            || state.flags.current_for_conn(conn_gen) != turn_gen)
    {
        return true;
    }
    let (events, finish) = if cancelled && msg_type == Some("user") {
        (state.parser.lock().await.finish_cancelled_tools(msg), None)
    } else {
        state.parser.lock().await.push(msg)
    };
    if !cancelled || is_init || msg_type == Some("user") {
        for event in events {
            if let DriverEvent::ExternalId { external_id } = &event {
                *state.external_id.lock().await = Some(external_id.clone());
            }
            if matches!(event, DriverEvent::ToolStarted { .. })
                && state.flags.is_active_uncancelled()
            {
                channel.observe_tool_start().await;
            }
            if state.events.send(event).is_err() {
                channel.shutdown().await;
                return false;
            }
        }
    }
    if let (Some(turn_gen), Some((ok, err, usage))) = (turn_gen, finish) {
        let meta = state.parser.lock().await.take_result_meta();
        let stopping = state
            .flags
            .current_and_cancelled_for_conn(conn_gen)
            .is_some_and(|(g, c)| g == turn_gen && c)
            || state.flags.is_stopped();
        let cancelled = stopping || meta.interrupted;
        let error = err
            .filter(|_| !cancelled)
            .map(|detail| result_error_with_code(&detail, meta.error_code, &state.mcp_servers));
        if !stopping {
            let held = HeldResult {
                ok,
                error: error.clone(),
                usage: usage.clone(),
            };
            let self_started =
                msg.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification");
            let hold = state.steer_ledger().hold(turn_gen, &held, self_started);
            if let Some(hold) = hold {
                state.parser.lock().await.continue_segment();
                state.watch_followup(channel, turn_gen, hold);
                return true;
            }
        } else {
            // CLI 没撤掉排着的插话时只能结束进程，否则停止后它会自己跑起来。
            let pending = state.steer_ledger().seal();
            if pending {
                state.detach_channel_and_reset_applied(channel).await;
            }
        }
        state
            .finish_turn_for_conn(turn_gen, channel, ok && !cancelled, cancelled, error, usage)
            .await;
    }
    true
}
