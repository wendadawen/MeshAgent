//! 会话控制原语：切换 Agent、排队提升、普通停止、停止全部与协作自动继续暂停/恢复。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, ModelSelection, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::{LiveSession, is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump::on_turn_finished;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::records::{ResolvedModel, resolve_provider_model};
use crate::sessions::turn::launch_promoted_message;
use crate::storage::AgentProfile;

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

/// `interrupt_session_all` 第一阶段（父锁内确认并确立暂停）的阶段结果。
pub(super) struct PreparedInterruptAll {
    first_err: Option<SessionError>,
    busy_children: Vec<Arc<LiveSession>>,
}

impl SessionManager {
    /// 同会话直接切换执行 Agent 或模型（仅空闲/出错态允许），各自保留并自动恢复对应原生线程。
    pub async fn switch_session_agent(
        &self,
        params: SwitchAgentParams,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(&params.session_id).await?;
        // 预热目标厂商探测缓存，避免首次冷探测持有会话 `action` 锁阻塞其余交互。
        let _ = self.engine.providers.probe_one(params.provider).await;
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

        let mut profiles = self
            .engine
            .store
            .get_agent_profiles(&prev.id)
            .await
            .map_err(engine::map_store)?;
        let saved = profiles
            .iter()
            .find(|profile| profile.provider == params.provider);
        let default_profile = saved.filter(|_| params.model.is_none());
        let ResolvedModel {
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } = resolve_provider_model(
            &self.engine.providers,
            params.provider,
            ModelSelection {
                model: params
                    .model
                    .or_else(|| default_profile.map(|profile| profile.model.clone())),
                effort: params
                    .effort
                    .or_else(|| default_profile.and_then(|profile| profile.effort.clone())),
                fast: default_profile.map_or(params.fast, |profile| profile.fast),
                thinking: default_profile.map_or(params.thinking, |profile| profile.thinking),
                context_tier: params
                    .context_tier
                    .or_else(|| default_profile.and_then(|profile| profile.context_tier.clone())),
            },
        )
        .await?;

        if prev.provider == params.provider
            && prev.model == model
            && prev.effort == effort
            && prev.fast == fast
            && prev.thinking == thinking
            && prev.context_tier == context_tier
        {
            return Ok(self.engine.enrich(prev).await);
        }

        let target_external_id = saved
            .filter(|profile| profile.provider != prev.provider)
            .and_then(|profile| profile.external_id.clone());
        let resumed = target_external_id.is_some();

        let outgoing_last_seq = self
            .engine
            .store
            .latest_seq()
            .await
            .map_err(engine::map_store)?;
        profiles.retain(|profile| profile.provider != prev.provider);
        profiles.push(AgentProfile {
            provider: prev.provider,
            model: prev.model.clone(),
            effort: prev.effort.clone(),
            fast: prev.fast,
            thinking: prev.thinking,
            context_tier: prev.context_tier.clone(),
            external_id: prev.external_id.clone(),
            last_seq: outgoing_last_seq,
        });

        let mut updated = prev.clone();
        updated.provider = params.provider;
        updated.model = model.clone();
        updated.effort = effort;
        updated.fast = fast;
        updated.thinking = thinking;
        updated.context_tier = context_tier;
        updated.external_id = target_external_id;
        updated.agent_models = profiles
            .iter()
            .map(|profile| (profile.provider, profile.to_model_pref()))
            .collect();
        updated.context_used = None;
        updated.context_limit = 0;
        updated.status = SessionStatus::Idle;
        updated.process_alive = false;
        updated.updated_at = now_ms();

        // 旧驱动立即分离并在后台异步退出，切换结果和注记在同一事务里落盘。
        let _ = live.detach_driver_async().await;
        let mut gate = live.persist_gate.lock().await;
        let _publish = self.engine.publish_lock.lock().await;
        let mut state = live.inner.lock().await;
        // 切换准备期间允许标记已读，提交时以当前内存快照为准。
        updated.unread = state.session.unread;
        let events = self
            .engine
            .store
            .save_session_switch_events(
                &updated,
                &profiles,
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
        state.pending_questions.clear();
        state.session = updated.clone();
        *gate = state.advance_rev();
        drop(state);
        for envelope in events {
            let _ = self.engine.events.send(envelope);
        }
        Ok(self.engine.enrich(updated).await)
    }

    /// 立即发送指定排队消息：空闲态直接拉起发送；忙态先打断当前轮次，收尾后立刻启动该消息。
    pub async fn promote_queued_message(
        &self,
        session_id: &str,
        queue_id: &str,
    ) -> Result<(bool, Option<String>), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (busy, is_top_level) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if !state.queue.iter().any(|item| item.id == queue_id) {
                return Err(SessionError::NotFound(queue_id.to_owned()));
            }
            (
                is_busy(state.session.status),
                state.session.parent_id.is_none(),
            )
        };
        if busy {
            control_locked(&self.engine, &live, Control::Promote(queue_id)).await?;
            return Ok((false, None));
        }
        let removed = live.inner.lock().await.take_queued(queue_id)?;
        launch_promoted_message(&self.engine, &live, removed, is_top_level).await?;
        Ok((false, None))
    }

    /// 仅打断当前会话的当前执行；顶层会话同步持久化暂停协作自动继续，直到用户主动继续。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let is_top_level = live.inner.lock().await.session.parent_id.is_none();
        control_locked(
            &self.engine,
            &live,
            Control::Stop {
                pause: is_top_level,
            },
        )
        .await
    }

    /// 受限入口：在子会话 `action` 锁内复核 `parent_id` 归属后打断其当前执行（不暂停任何顶层自动继续，不持双锁）。
    pub async fn interrupt_owned_child(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<(), SessionError> {
        let Some(live) = self.existing_owned_child_live(parent_id, child_id).await? else {
            return Err(SessionError::Idle);
        };
        live.touch().await;
        let _action = live.action.lock().await;
        Self::check_owned_child(&live.inner.lock().await.session, parent_id)?;
        self.ensure_active_top_parent(parent_id).await?;
        control_locked(&self.engine, &live, Control::Stop { pause: false }).await
    }

    /// 核对子会话归属与归档状态（在子锁内或未驻留快照上复用）。
    pub(in crate::sessions) fn check_owned_child(
        session: &Session,
        parent_id: &str,
    ) -> Result<(), SessionError> {
        if session.parent_id.as_deref() != Some(parent_id) {
            return Err(SessionError::InvalidInput(format!(
                "子会话 {} 不属于当前父会话，无权操作",
                session.id
            )));
        }
        if session.archived {
            return Err(SessionError::Archived);
        }
        Ok(())
    }

    /// 仅读取已驻留内存的子会话；未驻留时按库内快照核对归属与父态，避免无效请求污染 `lives`。
    pub(in crate::sessions) async fn existing_owned_child_live(
        &self,
        parent_id: &str,
        child_id: &str,
    ) -> Result<Option<Arc<LiveSession>>, SessionError> {
        if let Some(live) = self.lives.lock().await.get(child_id).cloned() {
            return Ok(Some(live));
        }
        let stored = self.stored_session(child_id).await?;
        Self::check_owned_child(&stored, parent_id)?;
        self.ensure_active_top_parent(parent_id).await?;
        Ok(self.lives.lock().await.get(child_id).cloned())
    }

    /// 复核父会话为顶层会话（允许已归档，供只读列表与回执确认复用）。
    pub(in crate::sessions) async fn ensure_top_level_parent(
        &self,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        let parent = self.get_session(parent_id).await?;
        if parent.parent_id.is_some() {
            return Err(SessionError::InvalidInput("目标会话不是顶层主会话".into()));
        }
        Ok(parent)
    }

    /// 复核父会话未归档且为顶层会话（仅读快照，不持有父 `action` 锁）。
    pub(in crate::sessions) async fn ensure_active_top_parent(
        &self,
        parent_id: &str,
    ) -> Result<Session, SessionError> {
        let parent = self.ensure_top_level_parent(parent_id).await?;
        if parent.archived {
            return Err(SessionError::Archived);
        }
        Ok(parent)
    }

    /// 停止全部：先在父 `action` 锁内按真实状态确认父或未归档直属子会话存在运行中工作，
    /// 再确立暂停并打断父会话；释放父锁后逐一打断已确认及新出现的忙碌直属子会话。
    /// 若已确认忙碌的子项在打断前自然完成，仍保留暂停直到用户主动继续且结果可查；
    /// 释放父锁后不再写回暂停标记，绝不覆盖并发的用户恢复或后续停止。
    pub async fn interrupt_session_all(&self, session_id: &str) -> Result<(), SessionError> {
        let prepared = self.prepare_interrupt_all(session_id).await?;
        self.finish_interrupt_all(prepared).await
    }

    /// 停止全部阶段一：在父 `action` 锁内确认运行中工作、确立暂停并打断父会话（如有）。
    pub(super) async fn prepare_interrupt_all(
        &self,
        session_id: &str,
    ) -> Result<PreparedInterruptAll, SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        let (archived, is_top_level, busy) = {
            let state = live.inner.lock().await;
            (
                state.session.archived,
                state.session.parent_id.is_none(),
                is_busy(state.session.status),
            )
        };
        if archived {
            return Err(SessionError::Archived);
        }
        if !is_top_level {
            // 单层子会话无下属，按单会话打断处理。
            control_locked(&self.engine, &live, Control::Stop { pause: false }).await?;
            return Ok(PreparedInterruptAll {
                first_err: None,
                busy_children: Vec::new(),
            });
        }
        let mut busy_children = self.live_busy_attached_children(session_id).await;
        if !busy && busy_children.is_empty() {
            return Err(SessionError::Idle);
        }
        let newly_paused = self
            .engine
            .store
            .try_pause_auto_continue(session_id)
            .await
            .map_err(engine::map_store)?;
        let mut first_err = None;
        if busy {
            // 暂停已由上方在父锁内确立；此处仅打断父执行，并在释放父锁前合并打断期间新出现的忙碌子项。
            let res = control_locked(&self.engine, &live, Control::Stop { pause: false }).await;
            for child in self.live_busy_attached_children(session_id).await {
                if !busy_children
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, &child))
                {
                    busy_children.push(child);
                }
            }
            if let Err(err) = res {
                if busy_children.is_empty() {
                    if newly_paused {
                        let _ = self
                            .engine
                            .store
                            .set_auto_continue_paused(session_id, false)
                            .await;
                    }
                    return Err(err);
                }
                if !matches!(err, SessionError::Idle) {
                    first_err = Some(err);
                }
            }
        }
        Ok(PreparedInterruptAll {
            first_err,
            busy_children,
        })
    }

    /// 停止全部阶段二：释放父锁后逐一打断已确认忙碌的直属子会话；不再改写父暂停标记。
    pub(super) async fn finish_interrupt_all(
        &self,
        prepared: PreparedInterruptAll,
    ) -> Result<(), SessionError> {
        let mut first_err = prepared.first_err;
        for child_live in prepared.busy_children {
            child_live.touch().await;
            let _child_action = child_live.action.lock().await;
            match control_locked(&self.engine, &child_live, Control::Stop { pause: false }).await {
                Ok(()) | Err(SessionError::Idle | SessionError::Archived) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 用户主动发消息或提升排队消息后，解除顶层会话的协作自动继续暂停标记（调用方持有 `live.action`）。
    pub(super) async fn clear_auto_continue_paused(
        &self,
        session_id: &str,
        is_top_level: bool,
    ) -> Result<(), SessionError> {
        if !is_top_level {
            return Ok(());
        }
        self.engine
            .store
            .set_auto_continue_paused(session_id, false)
            .await
            .map_err(engine::map_store)?;
        Ok(())
    }

    /// 扫描当前仍直属、未归档且处于运行/等待态的活跃子会话（仅短持 `lives` 与叶子 `inner` 锁）。
    async fn live_busy_attached_children(&self, parent_id: &str) -> Vec<Arc<LiveSession>> {
        let snapshot: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut busy_children = Vec::new();
        for live in snapshot {
            let state = live.inner.lock().await;
            if state.session.parent_id.as_deref() == Some(parent_id)
                && !state.session.archived
                && is_busy(state.session.status)
            {
                busy_children.push(Arc::clone(&live));
            }
        }
        busy_children
    }
}

/// 在调用方已持有 `live.action` 锁时对单个会话执行的控制动作。
enum Control<'a> {
    /// 打断当前轮次并搁置用户队列；`pause` 为真时同步持久化暂停协作自动继续。
    Stop { pause: bool },
    /// 忙态提升指定排队消息：移至队首并置 `Promoting`，打断收尾后立即以普通对话轮次启动。
    Promote(&'a str),
}

/// 单次优雅打断超时：超期后保留 `interrupting = true`，便于再次点击直接触发二段 Force Stop。
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(3);
/// 二段 Force Stop 等待旧进程退出的短超时，避免与后续新进程争抢原生线程或无限卡死。
const FORCE_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

/// 统一的打断控制入口：先确立队列闸门，再打断驱动；打断失败或超时保留 `interrupting` 以便二段强停。
async fn control_locked(
    engine: &Engine,
    live: &Arc<LiveSession>,
    ctl: Control<'_>,
) -> Result<(), SessionError> {
    let (session_id, driver, turn_id, prev_gate, already_interrupting, cold_launching) = {
        let state = live.inner.lock().await;
        if state.session.archived {
            return Err(SessionError::Archived);
        }
        if !is_busy(state.session.status) {
            return Err(SessionError::Idle);
        }
        let already_interrupting = state
            .current_turn
            .as_ref()
            .is_some_and(|turn| turn.interrupting);
        let cold_launching = state.cold_launching();
        if !already_interrupting && state.driver.is_none() && !cold_launching {
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        }
        (
            state.session.id.clone(),
            // 尚未投递的冷启动没有可打断的驱动，直接本地收尾，后台按 turn_id/driver_gen 放弃旧轮次。
            state.driver.clone().filter(|_| !cold_launching),
            state.turn_id().map(str::to_owned),
            state.gate,
            already_interrupting,
            cold_launching,
        )
    };
    let newly_paused = match ctl {
        Control::Stop { pause: true } => engine
            .store
            .try_pause_auto_continue(&session_id)
            .await
            .map_err(engine::map_store)?,
        _ => false,
    };
    // 二段 Force Stop：首段优雅打断后底层 CLI 仍无响应时，先短超时停旧驱动再后台兜底，并强制收尾解锁会话。
    if matches!(ctl, Control::Stop { .. }) && already_interrupting {
        let broadcast_held = {
            let mut state = live.inner.lock().await;
            let changed = state.gate != QueueGate::Held
                && (!state.queue.is_empty() || !state.system_queue.is_empty());
            if changed {
                state.gate = QueueGate::Held;
            }
            changed && !state.queue.is_empty()
        };
        if broadcast_held {
            let _ = live.edit_queue(engine, |_| Ok(())).await;
        }
        let _ = live.detach_driver_bounded(FORCE_STOP_WAIT_TIMEOUT).await;
        tracing::warn!(
            session_id,
            ?turn_id,
            "二段 Force Stop：强制分离挂死驱动并收尾回合"
        );
        return on_turn_finished(engine, live, false, true, None, None).await;
    }
    let mut promoted_from: Option<(String, usize)> = None;
    match ctl {
        Control::Stop { .. } => {
            let held_user_queue = {
                let mut state = live.inner.lock().await;
                if !state.queue.is_empty() || !state.system_queue.is_empty() {
                    state.gate = QueueGate::Held;
                }
                if cold_launching && state.driver.is_none() {
                    state.driver_gen = state.driver_gen.saturating_add(1);
                }
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.interrupting = true;
                }
                !state.queue.is_empty()
            };
            if held_user_queue {
                let _ = live.edit_queue(engine, |_| Ok(())).await;
            }
        }
        Control::Promote(queue_id) => {
            live.edit_queue(engine, |state| {
                let pos = state
                    .queue
                    .iter()
                    .position(|item| item.id == queue_id)
                    .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))?;
                if let Some(item) = state.queue.remove(pos) {
                    state.queue.push_front(item);
                }
                state.gate = QueueGate::Promoting;
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.interrupting = true;
                }
                promoted_from = Some((queue_id.to_owned(), pos));
                Ok(())
            })
            .await?;
        }
    }
    let Some(driver) = driver else {
        return on_turn_finished(engine, live, false, true, None, None).await;
    };
    let interrupt_res = match tokio::time::timeout(INTERRUPT_TIMEOUT, driver.interrupt()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(provider_err(err)),
        Err(_) => Err(SessionError::Provider(
            "打断当前轮次超时，请再次点击停止以强制终止".into(),
        )),
    };
    if let Err(err) = interrupt_res {
        // 保留 `turn.interrupting = true` 不回滚，使下一次停止可直接升级为二段 Force Stop。
        let restored_held_change = {
            let mut state = live.inner.lock().await;
            if state.turn_id() == turn_id.as_deref() {
                let changed = state.gate != prev_gate;
                state.gate = prev_gate;
                changed && !state.queue.is_empty()
            } else {
                false
            }
        };
        if let Some((qid, orig_pos)) = promoted_from {
            let _ = live
                .edit_queue(engine, |state| {
                    if let Some(cur) = state.queue.iter().position(|item| item.id == qid)
                        && cur != orig_pos
                        && let Some(item) = state.queue.remove(cur)
                    {
                        let dest = orig_pos.min(state.queue.len());
                        state.queue.insert(dest, item);
                    }
                    Ok(())
                })
                .await;
        } else if restored_held_change {
            let _ = live.edit_queue(engine, |_| Ok(())).await;
        }
        if newly_paused {
            let _ = engine
                .store
                .set_auto_continue_paused(&session_id, false)
                .await;
        }
        return Err(err);
    }
    Ok(())
}
