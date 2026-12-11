//! 会话切换时从 Hub 事件流生成交接，并保存超过单条预算的历史。

use std::path::PathBuf;

use mesh_protocol::{Event, EventEnvelope, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff_render::{COMBINED_MAX_BYTES, render_budgeted_transcript};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::records::resolve_provider_model;

const HANDOFF_BATCH_SIZE: u32 = 2000;
pub(super) const HANDOFF_ARCHIVE: &str = "handoff-raw.md";

pub(super) fn archive_path(data_dir: &std::path::Path, session_id: &str) -> PathBuf {
    data_dir
        .join("sessions")
        .join(session_id)
        .join(HANDOFF_ARCHIVE)
}

pub(super) struct PendingHandoff {
    inline: String,
    pub archive_path: Option<String>,
    dialogue_preserved: bool,
}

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

    loop {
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

pub(super) async fn build_handoff_context(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<PendingHandoff>, SessionError> {
    let events = load_events_since_clear(engine, session_id).await?;
    let rendered = render_budgeted_transcript(&events);
    if rendered.inline.trim().is_empty() {
        return Ok(None);
    }
    let archive_path = match rendered.full_raw {
        Some(raw) => Some(write_raw_archive(engine, session_id, &raw).await?),
        None => None,
    };
    Ok(Some(PendingHandoff {
        inline: rendered.inline,
        archive_path,
        dialogue_preserved: rendered.dialogue_preserved,
    }))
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
) -> Result<Option<PendingHandoff>, SessionError> {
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
        return build_handoff_context(engine, session_id).await;
    }
    Ok(None)
}

/// 先保留最新输入和归档入口，再分配剩余的单条消息预算。
pub(super) async fn wrap_with_handoff(
    engine: &Engine,
    session: &Session,
    handoff: &PendingHandoff,
    user_text: &str,
) -> Result<String, SessionError> {
    let note = match &handoff.archive_path {
        Some(path) if handoff.dialogue_preserved => {
            format!("工具记录已节选，完整原文在 `{path}`。")
        }
        Some(path) => format!(
            "下方包含用户要求及部分对话。继续执行旧任务前，先从 `{path}` 分段读取相关要求和进展。"
        ),
        None => String::new(),
    };
    let prompt = handoff_message(&note, &handoff.inline, user_text);
    if prompt.len() <= COMBINED_MAX_BYTES {
        return Ok(prompt);
    }
    let path = match &handoff.archive_path {
        Some(path) => path.clone(),
        None => write_raw_archive(engine, &session.id, &handoff.inline).await?,
    };
    let prompt = handoff_message(
        &format!("交接原文在 `{path}`。请先分段读取与最新请求相关的历史。"),
        "",
        user_text,
    );
    if session.provider == ProviderKind::Agy && prompt.len() > COMBINED_MAX_BYTES {
        return Err(SessionError::InvalidInput(
            "交接首轮消息超过 Antigravity 的单条安全上限，请将长文保存到项目文件后发送路径".into(),
        ));
    }
    Ok(prompt)
}

fn handoff_message(note: &str, inline: &str, user_text: &str) -> String {
    format!(
        "[会话交接上下文]\n以下是此前对话。回应末尾的最新请求，接续未完成的工作。{note}\n\n{inline}\n[交接上下文结束]\n\n[用户最新消息]\n{user_text}"
    )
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
    let handoff_path = handoff
        .as_ref()
        .and_then(|handoff| handoff.archive_path.clone());

    // 停掉旧常驻驱动，准备切到新厂商
    let _ = live.force_stop().await;

    let updated = {
        let mut state = live.inner.lock().await;
        state.pending_handoff = handoff;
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
) -> Result<String, SessionError> {
    let dir = engine.data_dir.join("sessions").join(session_id);
    let path = archive_path(&engine.data_dir, session_id);
    let tmp = dir.join(format!(".handoff-{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|err| SessionError::Storage(format!("创建交接目录失败: {err}")))?;
    let result = async {
        use tokio::io::AsyncWriteExt as _;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp).await?;
        file.write_all(raw_transcript.as_bytes()).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&tmp, &path).await
    }
    .await;
    if let Err(err) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(SessionError::Storage(format!("保存交接归档失败: {err}")));
    }
    Ok(path.to_string_lossy().into_owned())
}
