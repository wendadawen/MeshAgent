//! 会话中途无损切换 Agent / 账号的上下文交接模块。
//!
//! - 短历史（≤ 24,000 字符）：直接整理为原文上下文在下一轮首条消息前无损透传；
//! - 超长历史（> 24,000 字符）：全文落盘至 `~/.meshagent/sessions/<id>/handoff.md`，
//!   并在首轮交接指令中附最近上下文摘要与交接文件路径，由新 Agent 直接读取。

use std::fmt::Write as _;
use std::path::PathBuf;

use mesh_protocol::{Event, EventEnvelope, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::turn::publish_session;

const INLINE_HANDOFF_MAX_CHARS: usize = 24_000;
const TAIL_SUMMARY_CHARS: usize = 4_000;
const HANDOFF_BATCH_SIZE: u32 = 2000;
const HANDOFF_MAX_EVENTS: usize = 50_000;

/// 会话中途切换 Agent / 账号的入参。
pub struct SwitchAgentParams {
    pub session_id: String,
    pub provider: ProviderKind,
    pub account_id: Option<String>,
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

/// 生成待交给新 Agent 的交接上下文，返回 `(首轮前置提示, 可选 handoff.md 路径)`。
pub(super) async fn build_handoff_context(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<(String, Option<String>)>, SessionError> {
    let events = load_events_since_clear(engine, session_id).await?;
    let transcript = render_transcript(&events);
    if transcript.trim().is_empty() {
        return Ok(None);
    }

    if transcript.chars().count() <= INLINE_HANDOFF_MAX_CHARS {
        let prompt = format!(
            "[会话交接上下文]\n以下为本会话此前与另一位 Agent/账号的完整对话记录，请无损延续上下文继续协助用户，不要重复自我介绍或重做已完成的工作：\n\n{transcript}\n[交接上下文结束]"
        );
        return Ok(Some((prompt, None)));
    }

    let handoff_path = write_handoff_file(engine, session_id, &transcript).await?;
    let path_str = handoff_path.to_string_lossy().into_owned();
    let tail = tail_chars(&transcript, TAIL_SUMMARY_CHARS);
    let prompt = format!(
        "[会话交接上下文]\n本会话此前对话较长，完整原文已保存至 `{path_str}`（需要细节请直接读取该文件）。以下为最近一段记录：\n\n{tail}\n[交接上下文结束]"
    );
    Ok(Some((prompt, Some(path_str))))
}

/// 检查持久化事件流：若最近一次 `AgentSwitched` 之后尚未有成功完成的轮次（也未 `/clear`），重建交接上下文。
pub(super) async fn recover_pending_handoff(
    engine: &Engine,
    session_id: &str,
) -> Result<Option<String>, SessionError> {
    let events = load_events_since_clear(engine, session_id).await?;
    let needs_handoff = events
        .iter()
        .rev()
        .find(|e| {
            matches!(
                e.event,
                Event::AgentSwitched { .. }
                    | Event::TurnFinished { ok: true, .. }
                    | Event::SessionCleared
            )
        })
        .is_some_and(|e| matches!(e.event, Event::AgentSwitched { .. }));
    if !needs_handoff {
        return Ok(None);
    }
    Ok(build_handoff_context(engine, session_id)
        .await?
        .map(|(prompt, _)| prompt))
}

/// 把交接上下文前置到用户本轮输入前（仅发给底层驱动，不污染前端用户消息气泡）。
pub(super) fn wrap_with_handoff(handoff: &str, user_text: &str) -> String {
    format!("{handoff}\n\n[用户最新消息]\n{user_text}")
}

/// 执行会话中途切换 Agent / 账号（仅空闲或出错态允许）。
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

    let probe = engine
        .providers
        .probe_one(params.provider)
        .await
        .ok_or_else(|| {
            SessionError::Provider(format!("未注册厂商: {}", params.provider.as_str()))
        })?;
    if !probe.available {
        return Err(SessionError::Provider(format!(
            "{} CLI 当前不可用，请先确认已安装",
            probe.label
        )));
    }
    let account_id = validate_account_binding(engine, params.provider, params.account_id).await?;
    let model_explicit = params
        .model
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let model = match params.model {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => probe
            .default_model
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
    };
    let (effort, fast, thinking) = crate::sessions::records::normalize_model_params(
        &probe,
        &model,
        params.effort,
        params.fast,
        params.thinking,
        model_explicit,
    );

    // 幂等保护：目标厂商/账号/模型参数与当前一致时直接返回，防止连点重复杀进程与刷屏注记。
    if prev.provider == params.provider
        && prev.account_id == account_id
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

    // 停掉旧常驻驱动，准备切到新厂商/账号
    live.force_stop().await;

    let updated = {
        let mut state = live.inner.lock().await;
        state.pending_handoff = pending_prompt;
        state.in_flight_handoff = None;
        state.handoff_checked = true;
        state.session.provider = params.provider;
        state.session.account_id = account_id.clone();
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
    publish_session(engine, &updated).await?;
    engine::publish(
        engine,
        Some(&updated.id),
        Event::AgentSwitched {
            from_provider: prev.provider,
            from_account_id: prev.account_id,
            to_provider: params.provider,
            to_account_id: account_id,
            to_model: model,
            handoff_path,
        },
    )
    .await?;
    Ok(updated)
}

/// 校验会话绑定的账号是否存在且归属目标厂商。
pub(super) async fn validate_account_binding(
    engine: &Engine,
    provider: ProviderKind,
    account_id: Option<String>,
) -> Result<Option<String>, SessionError> {
    let Some(id) = account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let accounts = engine
        .store
        .list_accounts()
        .await
        .map_err(engine::map_store)?;
    let Some(found) = accounts.into_iter().find(|a| a.id == id) else {
        return Err(SessionError::InvalidInput(format!("账号不存在: {id}")));
    };
    if found.provider != provider {
        return Err(SessionError::InvalidInput(format!(
            "账号 {} 不属于 {}",
            found.label,
            provider.as_str()
        )));
    }
    Ok(Some(id))
}

async fn write_handoff_file(
    engine: &Engine,
    session_id: &str,
    transcript: &str,
) -> Result<PathBuf, SessionError> {
    let dir = engine.data_dir.join("sessions").join(session_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|err| SessionError::Storage(format!("创建会话交接目录失败: {err}")))?;
    let path = dir.join("handoff.md");
    tokio::fs::write(&path, transcript)
        .await
        .map_err(|err| SessionError::Storage(format!("写入 handoff.md 失败: {err}")))?;
    Ok(path)
}

/// 仅截取最近一次 `SessionCleared` 之后的真实对话与工具摘要。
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
                let brief: String = input_summary.chars().take(240).collect();
                let _ = writeln!(out, "- 调用工具 `{name}`: {brief}");
            }
            Event::ToolFinished {
                ok, output_summary, ..
            } => {
                let status = if *ok { "成功" } else { "失败" };
                let brief: String = output_summary.chars().take(240).collect();
                let _ = writeln!(out, "- 工具结果（{status}）: {brief}\n");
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
                let brief: String = request.prompt.chars().take(240).collect();
                let _ = writeln!(out, "- 助手提问：{brief}");
            }
            Event::QuestionResolved { answer, .. } => {
                let brief: String = answer.chars().take(240).collect();
                let _ = writeln!(out, "- 用户回答：{brief}\n");
            }
            Event::TurnFinished { .. } => flush_assistant(&mut assistant_buf, &mut out),
            _ => {}
        }
    }
    flush_assistant(&mut assistant_buf, &mut out);
    out
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(total - max_chars).collect()
}
