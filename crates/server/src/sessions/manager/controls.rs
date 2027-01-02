//! 会话控制原语：排队提升、普通停止与协作自动继续暂停/恢复。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::Session;

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, LiveState, is_busy, provider_err};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump::on_turn_finished;
use crate::sessions::queue_state::{QueueGate, queue_snapshot};
use crate::sessions::turn::launch_promoted_message;

impl SessionManager {
    /// 返回当前正在执行或等待审批的非归档会话总数（覆盖主会话与全部子会话）。
    pub async fn active_session_count(&self) -> usize {
        let lives: Vec<Arc<LiveSession>> = self.lives.lock().await.values().cloned().collect();
        let mut count = 0usize;
        for live in lives {
            let st = live.inner.lock().await;
            if !st.session.archived && is_busy(st.session.status) {
                count += 1;
            }
        }
        count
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
        let msg = live
            .inner
            .lock()
            .await
            .queue
            .iter()
            .find(|m| m.id == queue_id)
            .cloned()
            .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))?;
        // 用户手动发送，连续失败从头计数。
        live.inner.lock().await.consecutive_failures = 0;
        launch_promoted_message(&self.engine, &live, msg, is_top_level).await?;
        Ok((false, None))
    }

    /// 仅打断当前会话的当前执行；顶层会话同步持久化暂停协作自动继续，直到用户主动继续。
    pub async fn interrupt_session(&self, session_id: &str) -> Result<(), SessionError> {
        let target = self.observed_turn(session_id).await?;
        self.interrupt_observed(session_id, target.as_deref()).await
    }
    pub(super) async fn observed_turn(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, SessionError> {
        Ok(self
            .live_for(session_id)
            .await?
            .inner
            .lock()
            .await
            .turn_id()
            .map(str::to_owned))
    }
    pub(crate) async fn interrupt_observed(
        &self,
        session_id: &str,
        expected: Option<&str>,
    ) -> Result<(), SessionError> {
        let live = self.live_for(session_id).await?;
        live.touch().await;
        let _action = live.action.lock().await;
        // 带了轮次就只停那一轮。界面还没拿到编号时按用户意图停当前轮。
        let current = live.inner.lock().await.turn_id().map(str::to_owned);
        if current.is_none() || expected.is_some_and(|id| current.as_deref() != Some(id)) {
            return Err(SessionError::Idle);
        }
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
        let target = live.inner.lock().await.turn_id().map(str::to_owned);
        live.touch().await;
        let _action = live.action.lock().await;
        Self::check_owned_child(&live.inner.lock().await.session, parent_id)?;
        if target.is_none() || live.inner.lock().await.turn_id() != target.as_deref() {
            return Err(SessionError::Idle);
        }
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

    /// 用户主动发消息或提升排队消息后，解除顶层会话的协作自动继续暂停标记（调用方持有 `live.action`）。
    pub(in crate::sessions) async fn clear_auto_continue_paused(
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
        let waiting = state.waiting_resume();
        if !already_interrupting && state.driver.is_none() && !cold_launching && !waiting {
            return Err(SessionError::Provider("没有活跃的驱动会话".into()));
        }
        (
            state.session.id.clone(),
            // 尚未投递的冷启动没有可打断的驱动，直接本地收尾，后台按 turn_id/driver_gen 放弃旧轮次。
            state.driver.clone().filter(|_| !cold_launching && !waiting),
            state.turn_id().map(str::to_owned),
            state.gate,
            already_interrupting,
            cold_launching,
        )
    };
    if matches!(ctl, Control::Stop { pause: true }) {
        let _ = engine
            .store
            .try_pause_auto_continue(&session_id)
            .await
            .map_err(engine::map_store)?;
    }
    // 二段 Force Stop：首段优雅打断后底层 CLI 仍无响应时，先短超时停旧驱动再后台兜底，并强制收尾解锁会话；
    // 若用户此时触发 Promote，同样强制收尾挂死驱动并由 `settle_after_turn` 立刻拉起队首消息，避免卡死在 `Promoting`。
    if already_interrupting {
        match ctl {
            Control::Stop { .. } => {
                if live.inner.lock().await.hold_if_nonempty() {
                    live.broadcast_queue_state(engine, "二段 Force Stop").await;
                }
            }
            Control::Promote(queue_id) => {
                live.commit_queue_edit(
                    engine,
                    |state| build_promote_queue(state, queue_id),
                    |state, _| apply_promote_in_queue(state, queue_id),
                )
                .await?;
            }
        }
        live.detach_driver_bounded(FORCE_STOP_WAIT_TIMEOUT).await;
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
                let broadcast = state.hold_if_nonempty();
                if cold_launching && state.driver.is_none() {
                    state.driver_gen = state.driver_gen.saturating_add(1);
                }
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.interrupting = true;
                }
                broadcast
            };
            if held_user_queue {
                live.broadcast_queue_state(engine, "停止打断").await;
            }
        }
        Control::Promote(queue_id) => {
            let pos = live
                .commit_queue_edit(
                    engine,
                    |state| build_promote_queue(state, queue_id),
                    |state, pos| {
                        apply_promote_in_queue(state, queue_id);
                        pos
                    },
                )
                .await?;
            promoted_from = Some((queue_id.to_owned(), pos));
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
        // Promote 回滚队序与闸门时一并清除 `interrupting`，避免阻塞后续 steer/系统唤醒与掩盖真实崩溃；
        // Stop 保留 `interrupting = true` 以支持二段 Force Stop 且维持用户队列搁置态（不回滚为 Open），
        // 防止点击停止后驱动崩溃反而拉起排队消息；同时标 `interrupt_unconfirmed` 避免 EOF 被误吞为正常打断。
        let is_promote = promoted_from.is_some();
        {
            let mut state = live.inner.lock().await;
            if state.turn_id() == turn_id.as_deref() {
                if let Some(turn) = state.current_turn.as_mut() {
                    if is_promote {
                        turn.interrupting = false;
                        turn.interrupt_unconfirmed = false;
                    } else {
                        turn.interrupt_unconfirmed = true;
                    }
                }
                if is_promote {
                    state.gate = prev_gate;
                }
            }
        };
        if let Some((qid, orig_pos)) = promoted_from {
            super::queue_ops::rollback_promoted_queue_item(
                engine,
                live,
                &session_id,
                &qid,
                orig_pos,
            )
            .await;
        }
        return Err(err);
    }
    Ok(())
}

fn build_promote_queue(
    state: &LiveState,
    queue_id: &str,
) -> Result<(Vec<mesh_protocol::QueuedMessage>, bool, usize), SessionError> {
    let pos = state
        .queue
        .iter()
        .position(|item| item.id == queue_id)
        .ok_or_else(|| SessionError::NotFound(queue_id.to_owned()))?;
    let mut queue = queue_snapshot(&state.queue);
    if pos > 0 {
        let item = queue.remove(pos);
        queue.insert(0, item);
    }
    Ok((queue, false, pos))
}

fn apply_promote_in_queue(state: &mut LiveState, queue_id: &str) {
    if let Some(pos) = state.queue.iter().position(|item| item.id == queue_id)
        && pos > 0
        && let Some(item) = state.queue.remove(pos)
    {
        state.queue.push_front(item);
    }
    state.gate = QueueGate::Promoting;
    if let Some(turn) = state.current_turn.as_mut() {
        turn.interrupting = true;
    }
}
