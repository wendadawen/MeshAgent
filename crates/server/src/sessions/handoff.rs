//! 会话中途无损切换 Agent 的上下文交接模块（对标 T3 Code Portable Handoff）。
//!
//! - 单条交接消息严守 ≤ 140 KB UTF-8 护栏，杜绝触发 `agy` 等 CLI 的单条消息静默截断；
//! - 全部用户消息、助手回复、提问与回答优先 100% 原文直传；
//! - 仅当历次巨型工具 stdout 撑爆预算时自动精简早期工具输出，并将完整原始日志落盘至 `handoff-raw.md` 供按需读取。

use std::path::PathBuf;

use mesh_protocol::{Event, EventEnvelope, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff_render::{render_budgeted_transcript, wrap_safe_handoff};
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
    pub context_tier: Option<String>,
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

/// 生成待交给新 Agent 的交接上下文（对标 T3 Code：100% 保留对话正文、按单条上限自动精简早期巨型工具输出并归档原文备查）。
pub(super) async fn build_handoff_context(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<(String, Option<String>)>, SessionError> {
    let events = load_events_since_clear(engine, session_id).await?;
    let rendered = render_budgeted_transcript(&events);
    if rendered.inline.trim().is_empty() {
        return Ok(None);
    }
    let archive_note = if let Some(raw) = rendered.full_raw {
        match write_raw_archive(engine, session_id, &raw).await {
            Ok(path) => format!(
                "\n（说明：所有轮次的对话正文均已完整保留在下方；早期较长的原始工具输出已精简，完整工具日志归档于 `{}`，仅在需要核查旧日志细节时再读取。）",
                path.display()
            ),
            Err(_) => String::new(),
        }
    } else {
        String::new()
    };
    let prompt = format!(
        "[会话交接上下文]\n以下为本会话此前与另一位 Agent 的对话与工具记录，请无损延续上下文并直接回应末尾的 [用户最新消息]，不要重复自我介绍或重做已完成的工作：{archive_note}\n\n{}\n[交接上下文结束]",
        rendered.inline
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

/// 把交接上下文前置到用户本轮输入前（仅发给底层驱动，不污染前端用户消息气泡；严格保底最新消息不被 CLI 单条上限截断）。
pub(super) fn wrap_with_handoff(handoff: &str, user_text: &str) -> String {
    wrap_safe_handoff(handoff, user_text)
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

    let (model, effort, fast, thinking, context_tier) = resolve_provider_model(
        &engine.providers,
        params.provider,
        params.model,
        params.effort,
        params.fast,
        params.thinking,
        params.context_tier,
    )
    .await?;

    // 幂等保护：目标厂商与模型参数与当前一致时直接返回，防止连点重复杀进程与刷屏注记。
    if prev.provider == params.provider
        && prev.model == model
        && prev.effort == effort
        && prev.fast == fast
        && prev.thinking == thinking
        && prev.context_tier == context_tier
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
        state.session.context_tier = context_tier;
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

async fn write_raw_archive(
    engine: &Engine,
    session_id: &str,
    raw_transcript: &str,
) -> Result<PathBuf, SessionError> {
    let dir = engine.data_dir.join("sessions").join(session_id);
    let path = dir.join("handoff-raw.md");
    let tmp = dir.join("handoff-raw.md.tmp");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|err| SessionError::Storage(format!("创建交接目录失败: {err}")))?;
    tokio::fs::write(&tmp, raw_transcript.as_bytes())
        .await
        .map_err(|err| SessionError::Storage(format!("写入临时 handoff-raw.md 失败: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|err| SessionError::Storage(format!("保存 handoff-raw.md 失败: {err}")))?;
    Ok(path)
}
