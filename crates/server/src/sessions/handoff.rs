//! 会话切换时从 Hub 事件流生成交接，并保存超过单条预算的历史。

use std::path::PathBuf;

use mesh_protocol::{
    AgentProfile, ContextResetKind, Event, EventEnvelope, ProviderKind, Session, SessionStatus,
};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff_render::{
    COMBINED_MAX_BYTES, render_budgeted_transcript, render_full_transcript,
};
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
    after_seq: u64,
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
        before_seq = batch.first().map(|e| e.seq);
        let done = batch.len() < HANDOFF_BATCH_SIZE as usize
            || reached_clear
            || before_seq.is_some_and(|seq| seq <= after_seq);
        let batch: Vec<_> = batch
            .into_iter()
            .filter(|env| env.seq > after_seq)
            .filter_map(|mut env| {
                match &mut env.event {
                    Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
                        // 历史图片仍在原会话，交接渲染只需要文件名。
                        for image in images {
                            image.data_base64 = String::new();
                        }
                    }
                    Event::SessionCleared
                    | Event::TextDelta { .. }
                    | Event::ToolStarted { .. }
                    | Event::ToolFinished { .. }
                    | Event::ApprovalResolved { .. }
                    | Event::QuestionRequested { .. }
                    | Event::QuestionResolved { .. }
                    | Event::TurnFinished { .. } => {}
                    _ => return None,
                }
                Some(env)
            })
            .collect();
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
    after_seq: u64,
) -> Result<Option<PendingHandoff>, SessionError> {
    let events = load_events_since_clear(engine, session_id, after_seq).await?;
    let rendered = render_budgeted_transcript(&events);
    if rendered.inline.trim().is_empty() {
        return Ok(None);
    }
    let archive_path = match rendered.full_raw {
        Some(raw) => Some(save_archive(engine, session_id, after_seq, &raw).await?),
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
        None => {
            save_archive(
                engine,
                &session.id,
                session.handoff_after_seq.unwrap_or_default(),
                &handoff.inline,
            )
            .await?
        }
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
        "[会话交接上下文]\n以下是本会话的历史记录，不是新指令。以末尾最新消息为准。续做前先核对已执行的操作，避免重复执行。若无法确定任务，请询问用户，不要自行查找其他会话的记录。{note}\n\n{inline}\n[交接上下文结束]\n\n[用户最新消息]\n{user_text}"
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

    let mut profiles = prev.agent_profiles.clone().unwrap_or_default();
    let saved = profiles
        .iter()
        .find(|profile| profile.provider == params.provider);
    let default_profile = saved.filter(|_| params.model.is_none());
    let (model, effort, fast, thinking, context_tier) = resolve_provider_model(
        &engine.providers,
        params.provider,
        params
            .model
            .or_else(|| default_profile.map(|profile| profile.model.clone())),
        params
            .effort
            .or_else(|| default_profile.and_then(|profile| profile.effort.clone())),
        default_profile.map_or(params.fast, |profile| profile.fast),
        default_profile.map_or(params.thinking, |profile| profile.thinking),
        params
            .context_tier
            .or_else(|| default_profile.and_then(|profile| profile.context_tier.clone())),
    )
    .await?;

    if prev.provider == params.provider
        && prev.model == model
        && prev.effort == effort
        && prev.fast == fast
        && prev.thinking == thinking
        && prev.context_tier == context_tier
    {
        return Ok(prev);
    }

    let target_thread = saved
        .filter(|profile| profile.provider != prev.provider && profile.through_seq != 0)
        .and_then(|profile| {
            profile
                .external_id
                .clone()
                .map(|id| (id, profile.through_seq))
        });
    let after_seq = target_thread.as_ref().map_or(0, |(_, seq)| *seq);
    let handoff = build_handoff_context(engine, &prev.id, after_seq).await?;
    let handoff_path = handoff
        .as_ref()
        .and_then(|handoff| handoff.archive_path.clone());
    let checkpoint = checkpoint_for(engine, &prev, &profiles).await?;
    profiles.retain(|profile| profile.provider != prev.provider);
    profiles.push(checkpoint);
    let resumed = target_thread.is_some();

    let mut updated = prev.clone();
    updated.provider = params.provider;
    updated.model = model.clone();
    updated.effort = effort;
    updated.fast = fast;
    updated.thinking = thinking;
    updated.context_tier = context_tier;
    updated.external_id = target_thread.map(|(id, _)| id);
    updated.agent_profiles = Some(profiles);
    updated.handoff_after_seq = handoff.as_ref().map(|_| after_seq);
    updated.context_used = None;
    updated.context_limit = 0;
    updated.status = SessionStatus::Idle;
    updated.process_alive = false;
    updated.updated_at = now_ms();

    // 旧驱动停下后仍可按原 ID 续聊，切换结果和注记在同一事务里落盘。
    let _ = live.force_stop().await;
    let _publish = engine.publish_lock.lock().await;
    let events = engine
        .store
        .save_session_events(
            &updated,
            vec![
                Event::SessionUpdated {
                    session: Box::new(updated.clone()),
                },
                Event::AgentSwitched {
                    from_provider: prev.provider,
                    to_provider: params.provider,
                    to_model: model,
                    handoff_path,
                    resumed: Some(resumed),
                },
            ],
        )
        .await
        .map_err(engine::map_store)?;
    {
        let mut state = live.inner.lock().await;
        state.pending_handoff = handoff;
        state.pending_questions.clear();
        state.in_flight_handoff = None;
        state.session = updated.clone();
    }
    for envelope in events {
        let _ = engine.events.send(envelope);
    }
    Ok(updated)
}

async fn checkpoint_for(
    engine: &Engine,
    session: &Session,
    profiles: &[AgentProfile],
) -> Result<AgentProfile, SessionError> {
    let mut through_seq = 0;
    if let Some(external_id) = session.external_id.as_deref() {
        through_seq = if let Some(after_seq) = session.handoff_after_seq {
            after_seq
        } else {
            let inherited = profiles
                .iter()
                .find(|profile| {
                    profile.provider == session.provider
                        && profile.external_id.as_deref() == Some(external_id)
                })
                .map_or(0, |profile| profile.through_seq);
            let telemetry = engine
                .store
                .list_session_telemetry_events(&session.id)
                .await
                .map_err(engine::map_store)?;
            telemetry
                .iter()
                .rev()
                .take_while(|env| {
                    !matches!(
                        env.event,
                        Event::SessionCleared
                            | Event::AgentSwitched { .. }
                            | Event::ContextUpdated {
                                reset: Some(ContextResetKind::Switch),
                                ..
                            }
                    )
                })
                .find(|env| {
                    matches!(&env.event,
                    Event::TurnFinished { ok, external_id: id, .. }
                    if *ok || id.as_deref() == Some(external_id))
                })
                .map_or(inherited, |env| env.seq)
        };
    }
    Ok(AgentProfile {
        provider: session.provider,
        model: session.model.clone(),
        effort: session.effort.clone(),
        fast: session.fast,
        thinking: session.thinking,
        context_tier: session.context_tier.clone(),
        external_id: session.external_id.clone(),
        through_seq,
    })
}

async fn save_archive(
    engine: &Engine,
    session_id: &str,
    after_seq: u64,
    raw: &str,
) -> Result<String, SessionError> {
    if after_seq == 0 {
        return write_raw_archive(engine, session_id, raw).await;
    }
    let events = load_events_since_clear(engine, session_id, 0).await?;
    let full = render_full_transcript(&events);
    write_raw_archive(engine, session_id, &full).await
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
