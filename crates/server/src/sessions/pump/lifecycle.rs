//! 驱动事件泵生命周期收尾：进程存活态、原生线程标识/重置、回合提交与驱动关闭收尾。

use std::sync::Arc;

use mesh_protocol::{ContextResetKind, ErrorCode, ErrorPayload, SessionStatus, TurnUsage};

use crate::sessions::SessionError;
use crate::sessions::collab::CollabFinish;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, is_busy};

use crate::sessions::telemetry::context_boundary;
use crate::sessions::turn::{TurnOutcome, settle_after_turn, settle_turn};
use crate::util::now_ms;

pub(super) async fn on_process_state(
    engine: &Engine,
    live: &LiveSession,
    alive: bool,
) -> Result<(), SessionError> {
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        if state.session.process_alive == alive {
            return Ok(());
        }
        state.session.process_alive = alive;
        if alive {
            let now = now_ms();
            state.driver_started_at = Some(now);
            state.mark_active(now);
        } else {
            state.driver_started_at = None;
        }
        state.snapshot()
    };
    live.persist_snapshot(engine, rev, &session, None).await
}

pub(super) async fn apply_external_id(
    engine: &Engine,
    live: &LiveSession,
    external_id: String,
) -> Result<(), SessionError> {
    let ((rev, session), replaced) = {
        let mut state = live.inner.lock().await;
        let replaced = state
            .session
            .external_id
            .as_ref()
            .is_some_and(|id| id != &external_id);
        state.session.external_id = Some(external_id);
        if replaced {
            state.session.context_used = None;
        }
        state.session.updated_at = now_ms();
        (state.snapshot(), replaced)
    };
    let event = replaced.then(|| context_boundary(ContextResetKind::Switch));
    live.persist_snapshot(engine, rev, &session, event).await
}

/// 底层 CLI 续聊失败并重置原生线程时，清理失效线程标识、同步清零对应厂商档案游标并记录上下文切换边界。
pub(super) async fn on_session_reset(
    engine: &Engine,
    live: &LiveSession,
    reason: String,
) -> Result<(), SessionError> {
    tracing::warn!(%reason, "底层原生会话已重置，已清理失效线程标识");
    let (rev, session) = {
        let mut state = live.inner.lock().await;
        state.session.external_id = None;
        state.session.context_used = None;
        state.session.updated_at = now_ms();
        state.snapshot()
    };
    let mut profiles = engine
        .store
        .get_agent_profiles(&session.id)
        .await
        .map_err(engine::map_store)?;
    if let Some(profile) = profiles
        .iter_mut()
        .find(|p| p.provider == session.provider && (p.external_id.is_some() || p.last_seq != 0))
    {
        profile.external_id = None;
        profile.last_seq = 0;
        engine
            .store
            .save_agent_profiles(&session.id, &profiles)
            .await
            .map_err(engine::map_store)?;
    }
    live.persist_snapshot(
        engine,
        rev,
        &session,
        Some(context_boundary(ContextResetKind::Switch)),
    )
    .await
}

pub(in crate::sessions) async fn on_turn_finished(
    engine: &Engine,
    live: &Arc<LiveSession>,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<(), SessionError> {
    if commit_turn(engine, live, ok, interrupted, error, usage).await?
        && let Err(err) = settle_after_turn(engine, live).await
    {
        // 本轮已提交成功，后续队列收尾失败仅记日志，不得覆盖强停或回合终态提交结果。
        tracing::warn!("回合收尾后处理队列失败: {err}");
    }
    Ok(())
}

pub(in crate::sessions) async fn commit_turn(
    engine: &Engine,
    live: &LiveSession,
    ok: bool,
    interrupted: bool,
    error: Option<ErrorPayload>,
    usage: Option<TurnUsage>,
) -> Result<bool, SessionError> {
    let error =
        (!ok && !interrupted).then(|| error.unwrap_or_else(|| ErrorCode::TurnFailed.into()));
    // 等待自动继续时只接受停止：本次投递已经结束，迟到的失败或退出忽略。
    let waiting = {
        let state = live.inner.lock().await;
        state
            .waiting_resume()
            .then(|| state.turn_id().map(str::to_owned))
    };
    if waiting.is_some() && !interrupted {
        return Ok(false);
    }
    if let Some(error) = &error
        && crate::sessions::resume::try_wait(engine, live, error).await?
    {
        return Ok(false);
    }
    let (collab_parent, finished, broadcast_held) = {
        let mut state = live.inner.lock().await;
        let collab_parent = state
            .dispatched()
            .then(|| state.session.parent_id.clone())
            .flatten();
        // 用户结束了等待：连续失败从头计数。
        if waiting.is_some() {
            state.consecutive_failures = 0;
        }
        let Some((finished, broadcast_held)) =
            state.finish_with_queue(ok, interrupted, error.as_ref().map(|err| err.code))
        else {
            return Ok(false);
        };
        (collab_parent, finished, broadcast_held)
    };
    if let (Some(Some(turn_id)), Some(background)) = (waiting, engine.background()) {
        background.remove_resume(&live.id, &turn_id).await;
    }
    if broadcast_held {
        live.broadcast_queue_state(engine, "回合收尾时").await;
    }
    let outcome = TurnOutcome {
        ok,
        interrupted,
        error,
        usage,
        git_base_sha: None,
        git_head_sha: None,
    };
    let collab = CollabFinish::async_turn(collab_parent.as_deref());
    settle_turn(engine, live, &finished, outcome, collab).await?;
    Ok(true)
}

pub(super) async fn on_driver_closed(
    engine: &Engine,
    live: &Arc<LiveSession>,
    generation: u64,
) -> Result<(), SessionError> {
    let (idle, was_interrupting) = {
        let mut state = live.inner.lock().await;
        if state.driver_gen != generation {
            return Ok(());
        }
        state.driver = None;
        state.driver_started_at = None;
        state.applied_auto_compact = None;
        state.mcp_dirty = false;
        let was_alive = state.session.process_alive;
        state.session.process_alive = false;
        if is_busy(state.session.status) && !state.cold_launching() && !state.waiting_resume() {
            if state.current_turn.is_none() {
                // 兜底：异常进入忙态却无活跃回合时，清理残留待决并落 Error 快照，防止会话永久卡死。
                state.pending.clear();
                state.pending_questions.retain(|q| q.deferred);
                crate::sessions::pump::sync_pending_summary(&mut state);
                state.session.status = SessionStatus::Error;
                state.session.updated_at = now_ms();
                (Some(state.snapshot()), false)
            } else if state.interrupting() && !state.interrupt_unconfirmed() {
                // 用户主动打断且驱动已确认后直接 EOF 退出属于正常打断收尾；
                // 打断超时或失败未确认时不得吞掉崩溃，仍按 AgentExited 上报。
                (None, true)
            } else {
                (None, false)
            }
        } else if was_alive {
            state.session.updated_at = now_ms();
            (Some(state.snapshot()), false)
        } else {
            return Ok(());
        }
    };
    if let Some((rev, session)) = idle {
        return live.persist_snapshot(engine, rev, &session, None).await;
    }
    if was_interrupting {
        return on_turn_finished(engine, live, false, true, None, None).await;
    }
    on_turn_finished(
        engine,
        live,
        false,
        false,
        Some(ErrorCode::AgentExited.into()),
        None,
    )
    .await
}
