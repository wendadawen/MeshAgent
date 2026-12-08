//! 会话中途无损切换 Agent 的上下文交接模块。
//!
//! 始终将自最近一次 `/clear` 后的全部对话与工具记录完整直传给新 Agent（不再截断或落盘 `handoff.md`）；
//! 若上下文过大，由前端切换前与首轮超窗报错向用户明确提示先执行 `/compact`。

use std::fmt::Write as _;

use mesh_protocol::{Event, EventEnvelope, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::records::resolve_provider_model;

const HANDOFF_BATCH_SIZE: u32 = 2000;
const HANDOFF_MAX_EVENTS: usize = 50_000;

/// 会话中途切换 Agent 的入参。
pub struct SwitchAgentParams {
    pub session_id: String,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
}

/// 通过游标向前分页加载自最近一次 `/clear` 之后的完整会话事件，避免被流式 delta 数量截断。
async fn load_events_since_clear(
    engine: &Engine,
    session_id: &str,
) -> Result<Vec<EventEnvelope>, SessionError> {
    let mut batches: Vec<Vec<EventEnvelope>> = Vec::new();
    let mut before_seq: Option<u64> = None;
    let mut total = 0usize;

    while total < HANDOFF_MAX_EVENTS {
        let batch = engine
            .store
            .list_session_events_before(session_id, before_seq, HANDOFF_BATCH_SIZE)
            .await
            .map_err(engine::map_store)?;
        if batch.is_empty() {
            break;
        }
        let reached_clear = batch
            .iter()
            .any(|e| matches!(e.event, Event::SessionCleared));
        let done = batch.len() < HANDOFF_BATCH_SIZE as usize || reached_clear;
        before_seq = batch.first().map(|e| e.seq);
        total = total.saturating_add(batch.len());
        batches.push(batch);
        if done {
            break;
        }
    }

    let mut all = Vec::with_capacity(total);
    for batch in batches.into_iter().rev() {
        all.extend(batch);
    }
    Ok(all)
}

/// 生成待交给新 Agent 的完整交接上下文（全量直传，不再截断或写 `handoff.md`）。
pub(super) async fn build_handoff_context(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<(String, Option<String>)>, SessionError> {
    let events = load_events_since_clear(engine, session_id).await?;
    let transcript = render_transcript(&events);
    if transcript.trim().is_empty() {
        return Ok(None);
    }
    let prompt = format!(
        "[会话交接上下文]\n以下为本会话此前与另一位 Agent 的完整对话与工具记录，请无损延续全部上下文继续协助用户，不要重复自我介绍或重做已完成的工作：\n\n{transcript}\n[交接上下文结束]"
    );
    Ok(Some((prompt, None)))
}

/// 判断首轮完整交接报错是否疑似超出目标模型上下文窗口上限。
pub(super) fn is_context_overflow_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "context_length",
        "context length",
        "context window",
        "maximum context",
        "too long",
        "prompt is too long",
        "token limit",
        "max_tokens",
        "payload too large",
        "413",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// 检查持久化遥测事件流：若最近一次 `AgentSwitched` 之后尚未有成功完成的轮次，则重建交接上下文。
pub(super) async fn recover_pending_handoff(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<String>, SessionError> {
    let telemetry = engine
        .store
        .list_session_telemetry_events(session_id)
        .await
        .map_err(engine::map_store)?;
    let last_marker = telemetry.iter().rev().find(|e| {
        matches!(
            e.event,
            Event::AgentSwitched { .. }
                | Event::TurnFinished { ok: true, .. }
                | Event::SessionCleared
        )
    });
    if last_marker.is_some_and(|e| matches!(e.event, Event::AgentSwitched { .. })) {
        return Ok(build_handoff_context(engine, session_id)
            .await?
            .map(|(prompt, _)| prompt));
    }
    Ok(None)
}

/// 把交接上下文前置到用户本轮输入前（仅发给底层驱动，不污染前端用户消息气泡）。
pub(super) fn wrap_with_handoff(handoff: &str, user_text: &str) -> String {
    format!("{handoff}\n\n[用户最新消息]\n{user_text}")
}

/// 执行会话中途切换 Agent（仅空闲或出错态允许）。
pub(super) async fn switch_agent(
    engine: &Engine,
    live: &LiveSession,
    params: SwitchAgentParams,
) -> Result<Session, SessionError> {
    let _action = live.action.lock().await;
    let prev = {
        let state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if is_busy(state.session.status) || !state.queue.is_empty() {
            return Err(SessionError::Busy);
        }
        state.session.clone()
    };

    let (model, effort, fast, thinking) = resolve_provider_model(
        &engine.providers,
        params.provider,
        params.model,
        params.effort,
        params.fast,
        params.thinking,
    )
    .await?;

    // 幂等保护：目标厂商与模型参数与当前一致时直接返回，防止连点重复杀进程与刷屏注记。
    if prev.provider == params.provider
        && prev.model == model
        && prev.effort == effort
        && prev.fast == fast
        && prev.thinking == thinking
    {
        return Ok(prev);
    }

    // 先生成交接上下文再停旧驱动，避免交接失败时残留未广播的 process_alive=true 假状态。
    let handoff = build_handoff_context(engine, &prev.id).await?;
    let (pending_prompt, handoff_path) = match handoff {
        Some((prompt, path)) => (Some(prompt), path),
        None => (None, None),
    };

    // 停掉旧常驻驱动，准备切到新厂商
    let _ = live.force_stop().await;

    let updated = {
        let mut state = live.inner.lock().await;
        state.pending_handoff = pending_prompt;
        state.pending_questions.clear();
        state.in_flight_handoff = None;
        state.handoff_checked = true;
        state.session.provider = params.provider;
        state.session.model = model.clone();
        state.session.effort = effort;
        state.session.fast = fast;
        state.session.thinking = thinking;
        state.session.external_id = None;
        state.session.context_used = None;
        state.session.context_limit = 0;
        state.session.status = SessionStatus::Idle;
        state.session.process_alive = false;
        state.session.updated_at = now_ms();
        state.session.clone()
    };

    engine::persist(engine, &updated).await?;
    engine::publish_session(engine, &updated).await?;
    engine::publish(
        engine,
        Some(&updated.id),
        Event::AgentSwitched {
            from_provider: prev.provider,
            to_provider: params.provider,
            to_model: model,
            handoff_path,
        },
    )
    .await?;
    Ok(updated)
}

/// 渲染自最近一次 `SessionCleared` 之后的完整对话与工具记录（不做二次截断）。
fn render_transcript(events: &[EventEnvelope]) -> String {
    let start = events
        .iter()
        .rposition(|e| matches!(e.event, Event::SessionCleared))
        .map_or(0, |idx| idx + 1);
    let mut out = String::new();
    let mut assistant_buf = String::new();

    let flush_assistant = |buf: &mut String, out: &mut String| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            let _ = writeln!(out, "### 助手\n{trimmed}\n");
        }
        buf.clear();
    };

    for env in &events[start..] {
        match &env.event {
            Event::UserMessage { text, images } => {
                flush_assistant(&mut assistant_buf, &mut out);
                if images.is_empty() {
                    let _ = writeln!(out, "### 用户\n{}\n", text.trim());
                } else {
                    let names: Vec<&str> = images
                        .iter()
                        .map(|img| img.name.trim())
                        .filter(|n| !n.is_empty())
                        .collect();
                    let note = if names.is_empty() {
                        format!("（附带 {} 张图片）", images.len())
                    } else {
                        format!("（附带 {} 张图片：{}）", images.len(), names.join("、"))
                    };
                    let _ = writeln!(out, "### 用户\n{}\n{note}\n", text.trim());
                }
            }
            Event::TextDelta { text } => assistant_buf.push_str(text),
            Event::ToolStarted {
                name,
                input_summary,
                ..
            } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let _ = writeln!(out, "- 调用工具 `{name}`: {input_summary}");
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let status = if *ok { "成功" } else { "失败" };
                let _ = writeln!(out, "- 工具结果（{status}）: {output_summary}\n");
            }
            Event::ApprovalResolved { decision, .. } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let label = match decision {
                    mesh_protocol::ApprovalDecision::Allow => "已批准",
                    mesh_protocol::ApprovalDecision::Deny => "已拒绝",
                };
                let _ = writeln!(out, "- 工具审批决策：{label}\n");
            }
            Event::QuestionRequested { request } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let _ = writeln!(out, "- 助手提问：{}", request.prompt);
            }
            Event::QuestionResolved { answer, .. } => {
                flush_assistant(&mut assistant_buf, &mut out);
                let _ = writeln!(out, "- 用户回答：{answer}\n");
            }
            Event::TurnFinished { .. } => flush_assistant(&mut assistant_buf, &mut out),
            _ => {}
        }
    }
    flush_assistant(&mut assistant_buf, &mut out);
    out
}
