//! 活跃会话快照、归档单事务落盘与驱动卸载退役：保证版本单调提交与广播序号严格递增。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{Event, Session, SessionStatus};
use mesh_providers::DriverSession;

use super::{LiveSession, SessionSnapshot, TakenDriver};
use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::queue_state::QueueGate;
use crate::util::now_ms;

/// 等待旧驱动 `stop()` 退出的有界超时，避免单点挂起死锁 `live.action` 或队头阻塞全局收割。
pub(in crate::sessions) const STOP_DRIVER_TIMEOUT: Duration = Duration::from_secs(3);

impl LiveSession {
    /// 单事务提交归档/恢复（含 `SessionUpdated` 与可选的 `TurnFinished`/`QueueUpdated`/`*Resolved`），
    /// 仅在数据库落盘成功后精准更新内存字段、清理队列/待决审批/在途回答并同步摘除驱动返回给调用方停止，
    /// 绝不在 SQLite 落盘前强杀驱动导致失败后会话永久卡死。
    pub(in crate::sessions) async fn commit_archive(
        &self,
        engine: &Engine,
        next: &Session,
        mut extra_events: Vec<Event>,
        archiving: bool,
    ) -> Result<(Session, TakenDriver), SessionError> {
        let mut last = self.persist_gate.lock().await;
        let mut enriched = next.clone();
        engine.enrich_session(&mut enriched).await;
        let mut events = Vec::with_capacity(1 + extra_events.len());
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        events.append(&mut extra_events);
        let _guard = engine.publish_lock.lock().await;
        let saved = engine
            .store
            .save_session_events(next, events)
            .await
            .map_err(engine::map_store)?;
        let (committed, taken) = {
            let mut state = self.inner.lock().await;
            let taken = if archiving {
                let _ = state.finish_turn_state(false, true);
                state.queue.clear();
                state.pending.clear();
                state.pending_questions.clear();
                state.in_flight_deferred_answers.clear();
                state.gate = QueueGate::Open;
                state.consecutive_failures = 0;
                state.session.archived = true;
                state.session.pinned_at = None;
                state.session.status = SessionStatus::Idle;
                state.session.process_alive = false;
                state.session.pending_summary = None;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
                state.take_driver()
            } else {
                state.session.archived = false;
                state.session.status = SessionStatus::Idle;
                state.session.unread = false;
                state.session.updated_at = next.updated_at;
                (None, None)
            };
            *last = state.advance_rev();
            (state.session.clone(), taken)
        };
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok((committed, taken))
    }

    /// 会话内有序提交。历史快照（`rev <= *last`）可以丢弃，独立的审批、上下文等业务事件仍须发布。
    pub(in crate::sessions) async fn persist_snapshot(
        &self,
        engine: &Engine,
        rev: u64,
        session: &Session,
        event: Option<Event>,
    ) -> Result<(), SessionError> {
        let mut last = self.persist_gate.lock().await;
        if rev <= *last {
            if let Some(event) = event {
                engine::publish(engine, Some(&session.id), event).await?;
            }
            return Ok(());
        }
        let mut enriched = session.clone();
        engine.enrich_session(&mut enriched).await;
        let _guard = engine.publish_lock.lock().await;
        let mut events = Vec::with_capacity(2);
        events.extend(event);
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        let saved = engine
            .store
            .save_session_events(session, events)
            .await
            .map_err(engine::map_store)?;
        *last = rev;
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(())
    }

    /// 按 `persist_gate -> inner -> publish_lock` 顺序原子构造候选快照、落盘并精准提交内存字段；
    /// SQLite 失败时内存保持不变，彻底杜绝 `rev` 撞号、静默跳过与并发覆盖 `unread`/`process_alive`。
    pub(in crate::sessions) async fn commit_session_update<F, G>(
        &self,
        engine: &Engine,
        build: F,
        apply_mem: G,
    ) -> Result<Session, SessionError>
    where
        F: FnOnce(&super::LiveState) -> Result<Session, SessionError>,
        G: FnOnce(&mut super::LiveState, &Session),
    {
        self.commit_session_event(engine, None, build, apply_mem)
            .await
    }

    /// 同 `commit_session_update`，并可在同一事务内附带一条业务事件（如 `ApprovalResolved` / `QuestionResolved`）。
    pub(in crate::sessions) async fn commit_session_event<F, G>(
        &self,
        engine: &Engine,
        event: Option<Event>,
        build: F,
        apply_mem: G,
    ) -> Result<Session, SessionError>
    where
        F: FnOnce(&super::LiveState) -> Result<Session, SessionError>,
        G: FnOnce(&mut super::LiveState, &Session),
    {
        let mut gate = self.persist_gate.lock().await;
        let candidate = {
            let state = self.inner.lock().await;
            build(&state)?
        };
        self.save_and_apply_locked(engine, &mut gate, candidate, event, |state, cand| {
            apply_mem(state, cand);
        })
        .await
    }

    /// 原子构造 `(候选快照, 可选业务事件, 内存载荷)`，在 `persist_gate -> publish_lock` 落盘后再回写内存并广播，
    /// 保证内存可见态与广播序号严格不早于 SQLite 持久化（`build` 返回 `Ok(None)` 时幂等跳过）。
    pub(in crate::sessions) async fn commit_session_built_event<T, F, G>(
        &self,
        engine: &Engine,
        build: F,
        apply_mem: G,
    ) -> Result<Option<Session>, SessionError>
    where
        F: FnOnce(&super::LiveState) -> Result<Option<(Session, Option<Event>, T)>, SessionError>,
        G: FnOnce(&mut super::LiveState, &Session, T),
    {
        let mut gate = self.persist_gate.lock().await;
        let Some((candidate, event, payload)) = ({
            let state = self.inner.lock().await;
            build(&state)?
        }) else {
            return Ok(None);
        };
        self.save_and_apply_locked(engine, &mut gate, candidate, event, move |state, cand| {
            apply_mem(state, cand, payload);
        })
        .await
        .map(Some)
    }

    async fn save_and_apply_locked<G>(
        &self,
        engine: &Engine,
        gate: &mut u64,
        candidate: Session,
        event: Option<Event>,
        apply_mem: G,
    ) -> Result<Session, SessionError>
    where
        G: FnOnce(&mut super::LiveState, &Session),
    {
        let mut enriched = candidate.clone();
        engine.enrich_session(&mut enriched).await;
        let _guard = engine.publish_lock.lock().await;
        let mut events = Vec::with_capacity(2);
        events.extend(event);
        events.push(Event::SessionUpdated {
            session: Box::new(enriched),
        });
        let saved = engine
            .store
            .save_session_events(&candidate, events)
            .await
            .map_err(engine::map_store)?;
        {
            let mut state = self.inner.lock().await;
            apply_mem(&mut state, &candidate);
            *gate = state.advance_rev();
        }
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(candidate)
    }

    /// 非阻塞尝试卸载空闲驱动（无法立刻拿到 `action` 锁则跳过，供全量标脏与按厂商回收消除队头阻塞）。
    pub(in crate::sessions) async fn try_detach_if_idle(&self, engine: &Engine) -> bool {
        let Ok(_action) = self.action.try_lock() else {
            return false;
        };
        self.detach_if_idle_locked(engine, None).await
    }

    /// 在调用方已持有 `self.action` 锁的前提下，空闲时卸载并停止底层驱动（避免事件泵自死锁）。
    pub(in crate::sessions) async fn detach_if_idle_locked(
        &self,
        engine: &Engine,
        min_idle: Option<Duration>,
    ) -> bool {
        let taken = {
            let mut state = self.inner.lock().await;
            if state.driver.is_none() || !state.can_detach_driver() {
                return false;
            }
            if let Some(limit) = min_idle
                && state.idle_elapsed(now_ms()) < limit
            {
                return false;
            }
            state.take_driver()
        };
        self.retire_and_persist(engine, taken, true).await
    }

    /// 退役已摘除的驱动；若仍有非冷启动活跃回合或处于忙态，同步失败收尾（含协作 `CollabFinish`），
    /// 绝不把活跃回合遗弃在已递增的 `driver_gen` 之后导致会话永久卡死 `Running`/`WaitingApproval`。
    pub(in crate::sessions) async fn retire_driver_and_settle_turn(
        &self,
        engine: &Engine,
        taken: TakenDriver,
        wait: bool,
        err_detail: String,
    ) {
        let (finish_state, broadcast_held, idle_err_snapshot) = {
            let mut state = self.inner.lock().await;
            if state.cold_launching() || state.waiting_resume() {
                (None, false, None)
            } else if state.current_turn.is_some() {
                let broadcast_held = state.hold_if_nonempty();
                let collab_parent = state
                    .dispatched()
                    .then(|| state.session.parent_id.clone())
                    .flatten();
                // 配置同步失败需要先暂停，再与驱动自行退出共用同一轮次计数。
                let fin = state
                    .finish_with_queue(false, false, Some(mesh_protocol::ErrorCode::AgentExited))
                    .map(|(finished, _)| (finished, collab_parent));
                (fin, broadcast_held, None)
            } else if super::is_busy(state.session.status) {
                let broadcast_held = state.hold_if_nonempty();
                state.pending.clear();
                state.pending_questions.retain(|q| q.deferred);
                crate::sessions::pump::sync_pending_summary(&mut state);
                state.session.status = SessionStatus::Error;
                state.session.updated_at = now_ms();
                (None, broadcast_held, Some(state.snapshot()))
            } else {
                (None, false, None)
            }
        };
        if let Some((finished, collab_parent)) = finish_state {
            let _ = retire_driver(taken, wait).await;
            if broadcast_held {
                self.broadcast_queue_state(engine, "摘除异常驱动收尾时")
                    .await;
            }
            let outcome = crate::sessions::turn::TurnOutcome {
                ok: false,
                interrupted: false,
                error: Some(mesh_protocol::ErrorPayload::new(
                    mesh_protocol::ErrorCode::AgentExited,
                    err_detail,
                )),
                usage: None,
                git_base_sha: None,
                git_head_sha: None,
            };
            let collab =
                crate::sessions::collab::CollabFinish::async_turn(collab_parent.as_deref());
            if let Err(err) =
                crate::sessions::turn::settle_turn(engine, self, &finished, outcome, collab).await
            {
                tracing::warn!(session_id = %self.id, "摘除驱动后收尾活跃回合失败: {err}");
            }
        } else if let Some((rev, session)) = idle_err_snapshot {
            let _ = retire_driver(taken, wait).await;
            if broadcast_held {
                self.broadcast_queue_state(engine, "摘除异常驱动收尾时")
                    .await;
            }
            if let Err(err) = self.persist_snapshot(engine, rev, &session, None).await {
                tracing::warn!(session_id = %session.id, "持久化忙态无回合摘驱错误快照失败: {err}");
            }
        } else {
            let _ = self.retire_and_persist(engine, taken, wait).await;
        }
    }

    /// 退役已摘除的驱动并立即持久化广播离线快照，返回是否真有驱动被回收。
    pub(in crate::sessions) async fn retire_and_persist(
        &self,
        engine: &Engine,
        taken: TakenDriver,
        wait: bool,
    ) -> bool {
        let had_driver = taken.0.is_some();
        if let Some((rev, session)) = retire_driver(taken, wait).await
            && let Err(err) = self.persist_snapshot(engine, rev, &session, None).await
        {
            tracing::warn!(session_id = %session.id, "持久化驱动离线快照失败: {err}");
        }
        had_driver
    }

    async fn detach_driver(&self, wait: bool) -> Option<SessionSnapshot> {
        let taken = self.inner.lock().await.take_driver();
        retire_driver(taken, wait).await
    }

    #[cfg(test)]
    pub(in crate::sessions) async fn force_stop(&self) {
        let _ = self.detach_driver(true).await;
    }

    /// 优雅停机专用：先排空驱动已交付的事件，再摘除并有界停止驱动；若停机时仍在跑轮次，落盘 `TurnFinished(interrupted=true)` 与离线 `Idle` 快照，
    /// 避免下次启动误判为异常崩溃；空闲会话停机不再向持久事件流写入冗余的 `driver_online=false` 快照。
    pub(in crate::sessions) async fn graceful_stop_for_shutdown(&self, engine: &Engine) {
        self.draining.closed().await;
        let _action = self.action.lock().await;
        let taken = self.inner.lock().await.take_driver();
        let finish_state = {
            let mut state = self.inner.lock().await;
            let collab_parent = state
                .dispatched()
                .then(|| state.session.parent_id.clone())
                .flatten();
            // 等待中的回合原样留在库里，下次启动接回。
            (!state.waiting_resume())
                .then(|| state.finish_turn_state(false, true))
                .flatten()
                .map(|finished| (finished, collab_parent))
        };
        if let Some((finished, collab_parent)) = finish_state {
            let outcome = crate::sessions::turn::TurnOutcome {
                ok: false,
                interrupted: true,
                error: None,
                usage: None,
                git_base_sha: None,
                git_head_sha: None,
            };
            let collab =
                crate::sessions::collab::CollabFinish::async_turn(collab_parent.as_deref());
            if let Err(err) =
                crate::sessions::turn::settle_turn(engine, self, &finished, outcome, collab).await
            {
                tracing::warn!(session_id = %self.id, "优雅停机收尾运行中回合失败: {err}");
            }
        }
        drop(_action);
        let _ = retire_driver(taken, true).await;
    }

    /// 立即分离旧驱动并在后台异步终止子进程，返回需广播的离线快照（供事件泵异常中止时无阻塞回收）。
    pub(in crate::sessions) async fn detach_driver_async(&self) -> Option<SessionSnapshot> {
        self.detach_driver(false).await
    }

    /// 先在有界短超时内等待旧驱动退出，超时则交由已派生的后台任务继续兜底收尾。
    pub(in crate::sessions) async fn detach_driver_bounded(&self, timeout: Duration) {
        let (driver, _) = self.inner.lock().await.take_driver();
        if let Some(driver) = driver {
            stop_driver_bounded(driver, timeout).await;
        }
    }
}

/// 所有摘除旧驱动入口的统一收尾：回收进程（`wait` 决定是否有界等待退出）并交还待广播的离线快照。
async fn retire_driver((driver, snapshot): TakenDriver, wait: bool) -> Option<SessionSnapshot> {
    if let Some(driver) = driver {
        if wait {
            stop_driver_bounded(driver, STOP_DRIVER_TIMEOUT).await;
        } else {
            spawn_stop_driver(driver);
        }
    }
    snapshot
}

/// 有界等待驱动停止：超时后交由已派生任务后台兜底，绝不永久持锁卡死调用方。
pub(in crate::sessions) async fn stop_driver_bounded(
    driver: Arc<dyn DriverSession>,
    timeout: Duration,
) {
    let handle = tokio::spawn(stop_driver(driver));
    if tokio::time::timeout(timeout, handle).await.is_err() {
        tracing::warn!(
            timeout_ms = timeout.as_millis() as u64,
            "关闭驱动超时，已交由后台继续收尾"
        );
    }
}

pub(in crate::sessions) fn spawn_stop_driver(driver: Arc<dyn DriverSession>) {
    tokio::spawn(stop_driver(driver));
}

pub(in crate::sessions) async fn stop_driver(driver: Arc<dyn DriverSession>) {
    if let Err(err) = driver.stop().await {
        tracing::warn!("关闭多余驱动失败: {err}");
    }
}
