//! 会话切换时从 Hub 事件流生成交接，并保存超过单条预算的历史。

use std::path::PathBuf;

use mesh_protocol::{Event, EventEnvelope, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::handoff_render::{
    COMBINED_MAX_BYTES, render_budgeted_transcript, render_full_transcript,
};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::records::resolve_provider_model;
use crate::storage::{AgentCheckpoint, SessionHandoff};

const HANDOFF_BATCH_SIZE: u32 = 1000;
/// 单次交接向回扫描的持久化事件条数上限，避免超长会话（数十万事件）扫全表卡顿。
const HANDOFF_MAX_SCAN_EVENTS: usize = 4000;
/// 单次交接向回扫描累计保留的事件正文体量上限（8 MiB），避免巨型工具输出耗尽内存。
const HANDOFF_MAX_COLLECT_BYTES: usize = 8 * 1024 * 1024;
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
    history_truncated: bool,
}

#[cfg(test)]
impl PendingHandoff {
    pub(super) fn stub_for_test() -> Self {
        Self {
            inline: "上下文交接".into(),
            archive_path: None,
            dialogue_preserved: true,
            history_truncated: false,
        }
    }
}

struct LoadedHandoffEvents {
    events: Vec<EventEnvelope>,
    truncated: bool,
}

fn event_text_bytes(event: &Event) -> usize {
    match event {
        Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => text.len(),
        Event::TextDelta { text } => text.len(),
        Event::ToolStarted {
            name,
            input_summary,
            ..
        } => name.len() + input_summary.len(),
        Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } => output_summary.len() + input_summary.as_deref().map_or(0, str::len),
        Event::QuestionRequested { request } => request
            .items
            .iter()
            .map(|item| item.prompt.len())
            .sum::<usize>(),
        Event::QuestionResolved { answer, .. } => answer.len(),
        _ => 64,
    }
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

/// 通过游标从尾部有界向前分页加载会话事件，严格限制扫描行数与体量。
async fn load_events_for_handoff(
    engine: &Engine,
    session_id: &str,
    after_seq: u64,
    before_seq_exclusive: Option<u64>,
) -> Result<LoadedHandoffEvents, SessionError> {
    let mut batches: Vec<Vec<EventEnvelope>> = Vec::new();
    let mut before_seq: Option<u64> = before_seq_exclusive;
    let mut total = 0usize;
    let mut scanned = 0usize;
    let mut collected_bytes = 0usize;
    let mut truncated = false;

    loop {
        let remaining = HANDOFF_MAX_SCAN_EVENTS.saturating_sub(scanned);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let limit = (remaining as u32).min(HANDOFF_BATCH_SIZE);
        let batch = engine
            .store
            .list_session_events_before(session_id, before_seq, limit)
            .await
            .map_err(engine::map_store)?;
        if batch.is_empty() {
            break;
        }
        let raw_len = batch.len();
        scanned = scanned.saturating_add(raw_len);
        before_seq = batch.first().map(|e| e.seq);
        let reached_boundary =
            raw_len < limit as usize || before_seq.is_some_and(|seq| seq <= after_seq);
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
                    Event::TextDelta { .. }
                    | Event::ToolStarted { .. }
                    | Event::ToolFinished { .. }
                    | Event::ApprovalResolved { .. }
                    | Event::QuestionRequested { .. }
                    | Event::QuestionResolved { .. }
                    | Event::TurnFinished { .. } => {}
                    _ => return None,
                }
                collected_bytes = collected_bytes.saturating_add(event_text_bytes(&env.event));
                Some(env)
            })
            .collect();
        total = total.saturating_add(batch.len());
        batches.push(batch);
        if reached_boundary {
            break;
        }
        if scanned >= HANDOFF_MAX_SCAN_EVENTS || collected_bytes >= HANDOFF_MAX_COLLECT_BYTES {
            truncated = true;
            break;
        }
    }

    let mut all = Vec::with_capacity(total);
    for batch in batches.into_iter().rev() {
        all.extend(batch);
    }
    Ok(LoadedHandoffEvents {
        events: all,
        truncated,
    })
}

pub(super) async fn build_handoff_context(
    engine: &Engine,
    session_id: &str,
    after_seq: u64,
    before_seq_exclusive: Option<u64>,
) -> Result<Option<PendingHandoff>, SessionError> {
    let loaded =
        load_events_for_handoff(engine, session_id, after_seq, before_seq_exclusive).await?;
    let rendered = render_budgeted_transcript(&loaded.events);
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
        history_truncated: loaded.truncated,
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
    handoff_after_seq: Option<u64>,
    handoff: &PendingHandoff,
    user_text: &str,
) -> Result<String, SessionError> {
    let mut note = match &handoff.archive_path {
        Some(path) if handoff.dialogue_preserved => {
            format!("工具记录已节选，完整原文在 `{path}`。")
        }
        Some(path) => format!(
            "下方包含用户要求及部分对话。继续执行旧任务前，先从 `{path}` 分段读取相关要求和进展。"
        ),
        None => String::new(),
    };
    if handoff.history_truncated {
        note.push_str("更早的历史事件超出交接窗口，下方仅包含最近记录。");
    }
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
                handoff_after_seq.unwrap_or_default(),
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
    let (prev, prev_handoff_after_seq) = {
        let state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if is_busy(state.session.status) || !state.queue.is_empty() {
            return Err(SessionError::Busy);
        }
        (state.session.clone(), state.handoff_after_seq)
    };

    let mut profiles = engine
        .store
        .get_session_handoff(&prev.id)
        .await
        .map_err(engine::map_store)?
        .profiles;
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
    // 切换主路径仅走索引检查是否存在待交接事件，真正构建交接与写归档延迟至下一轮发消息时按需执行。
    let has_handoff = engine
        .store
        .has_handoff_events_after(&prev.id, after_seq)
        .await
        .map_err(engine::map_store)?;
    let checkpoint = checkpoint_for(engine, &prev, prev_handoff_after_seq, &profiles).await?;
    profiles.retain(|profile| profile.provider != prev.provider);
    profiles.push(checkpoint);
    let resumed = target_thread.is_some();
    let next_handoff_after_seq = has_handoff.then_some(after_seq);

    let mut updated = prev.clone();
    updated.provider = params.provider;
    updated.model = model.clone();
    updated.effort = effort;
    updated.fast = fast;
    updated.thinking = thinking;
    updated.context_tier = context_tier;
    updated.external_id = target_thread.map(|(id, _)| id);
    updated.agent_models = profiles
        .iter()
        .map(|profile| (profile.provider, profile.to_model_pref()))
        .collect();
    updated.context_used = None;
    updated.context_limit = 0;
    updated.status = SessionStatus::Idle;
    updated.process_alive = false;
    updated.updated_at = now_ms();

    let next_handoff = SessionHandoff {
        profiles,
        handoff_after_seq: next_handoff_after_seq,
    };

    // 旧驱动立即分离并在后台异步退出，切换结果和注记在同一事务里落盘。
    let _ = live.detach_driver_async().await;
    let _publish = engine.publish_lock.lock().await;
    let events = engine
        .store
        .save_session_handoff_events(
            &updated,
            &next_handoff,
            vec![
                Event::SessionUpdated {
                    session: Box::new(updated.clone()),
                },
                Event::AgentSwitched {
                    to_provider: params.provider,
                    to_model: model,
                    resumed: Some(resumed),
                },
            ],
        )
        .await
        .map_err(engine::map_store)?;
    {
        let mut state = live.inner.lock().await;
        state.pending_handoff = None;
        state.pending_questions.clear();
        state.in_flight_handoff = None;
        state.handoff_after_seq = next_handoff_after_seq;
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
    handoff_after_seq: Option<u64>,
    profiles: &[AgentCheckpoint],
) -> Result<AgentCheckpoint, SessionError> {
    let mut through_seq = 0;
    if let Some(external_id) = session.external_id.as_deref() {
        through_seq = if let Some(after_seq) = handoff_after_seq {
            after_seq
        } else {
            let inherited = profiles
                .iter()
                .find(|profile| {
                    profile.provider == session.provider
                        && profile.external_id.as_deref() == Some(external_id)
                })
                .map_or(0, |profile| profile.through_seq);
            engine
                .store
                .latest_checkpoint_seq(&session.id)
                .await
                .map_err(engine::map_store)?
                .unwrap_or(inherited)
        };
    }
    Ok(AgentCheckpoint {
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
    let loaded = load_events_for_handoff(engine, session_id, 0, None).await?;
    let full = render_full_transcript(&loaded.events);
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

/// 异步完成冷启动对话轮次：不占 `live.action` 执行驱动拉起与预热，随后在锁内核对 `turn_id`、补交接并投递驱动。
pub(super) async fn complete_cold_chat_turn(
    engine: Engine,
    live: std::sync::Arc<LiveSession>,
    turn_id: String,
    user_input_seq: Option<u64>,
    text: String,
    images: Vec<mesh_protocol::ImageAttachment>,
) {
    let ensure_res = live.ensure_driver(&engine).await;
    let _action = live.action.lock().await;
    {
        let mut state = live.inner.lock().await;
        if state.turn_id.as_deref() != Some(turn_id.as_str()) {
            return;
        }
        state.cold_launching = false;
    }
    if let Err(err) = ensure_res {
        let _ = crate::sessions::turn::finish_launch(
            &engine,
            &live,
            None,
            Err(mesh_providers::ProviderError::Process(err.to_string())),
        )
        .await;
        return;
    }
    let (driver, pending, session, handoff_after_seq) = {
        let mut state = live.inner.lock().await;
        (
            state.driver.clone(),
            state.pending_handoff.take(),
            state.session.clone(),
            state.handoff_after_seq,
        )
    };
    let Some(driver) = driver else {
        let _ = crate::sessions::turn::finish_launch(
            &engine,
            &live,
            None,
            Err(mesh_providers::ProviderError::Process(
                "会话驱动未就绪".into(),
            )),
        )
        .await;
        return;
    };
    let handoff = match (pending, handoff_after_seq) {
        (None, Some(seq)) => {
            match build_handoff_context(&engine, &session.id, seq, user_input_seq).await {
                Ok(ctx) => ctx,
                Err(err) => {
                    let _ = crate::sessions::turn::finish_launch(
                        &engine,
                        &live,
                        None,
                        Err(mesh_providers::ProviderError::Process(err.to_string())),
                    )
                    .await;
                    return;
                }
            }
        }
        (pending, _) => pending,
    };
    let driver_text = if let Some(ctx) = handoff.as_ref() {
        match wrap_with_handoff(&engine, &session, handoff_after_seq, ctx, &text).await {
            Ok(payload) => payload,
            Err(err) => {
                live.inner.lock().await.pending_handoff = handoff;
                let _ = crate::sessions::turn::finish_launch(
                    &engine,
                    &live,
                    None,
                    Err(mesh_providers::ProviderError::Process(err.to_string())),
                )
                .await;
                return;
            }
        }
    } else {
        if handoff_after_seq.is_some() {
            live.inner.lock().await.handoff_after_seq = None;
            let _ = engine.store.set_handoff_after_seq(&session.id, None).await;
        }
        text
    };
    if let Some(ctx) = handoff {
        live.inner.lock().await.in_flight_handoff = Some(ctx);
    }
    let outcome = driver
        .send_turn(mesh_providers::TurnInput {
            text: driver_text,
            images,
        })
        .await;
    let _ = crate::sessions::turn::finish_launch(&engine, &live, None, outcome).await;
}
